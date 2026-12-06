//! Statement-vs-expression context for brace groups, from the concrete syntax
//! tree.
//!
//! The navigation family's group reader decides whether a `{ … }` is an
//! **object literal** or a **statement block** from the flat token run alone
//! (`crate::features::navigation::type_syntax::this_group`). Most of that
//! decision is sound: a brace that follows `=`, `return`, `(` or `[` is a
//! value, and one at a statement boundary (`;`, `{`, `}`, `else`, `do`, …) is a
//! block. The **colon** is the one place the flat run cannot decide: a
//! `label:` block, a `case <expr>:` block and a ternary's `:` branch all place
//! a `:` immediately before the brace, and the case expression itself may
//! contain a ternary colon (`case a ? b : c: { … }`), so no backwards scan for
//! the nearest `case`/`default` is reliable.
//!
//! The parser *does* know the difference — a label's block and a case clause's
//! block are [`SyntaxKind::BlockStatement`] nodes, while a ternary branch is an
//! [`SyntaxKind::ObjectExpression`] — so this index reads that verdict off the
//! CST once per parsed file and answers it by brace position. It is the brace
//! counterpart of [`NamespaceIndex`](super::namespace::NamespaceIndex) and
//! [`LabelIndex`](super::labels::LabelIndex): the parse boundary supplies the
//! context, and no reader reverse-engineers it from flat tokens.
//!
//! # The object literal body is structured
//!
//! `` / (`d73a3b8`, "build structured object-literal member
//! nodes") replaced the parser's token-by-token skip of an object literal's
//! body with real member nodes, so an object body and everything inside it is
//! ordinary CST:
//!
//! * a method, getter, setter or `static` block is a
//!   [`SyntaxKind::FunctionDeclaration`] whose body is a
//!   [`SyntaxKind::BlockStatement`], so a `:`-preceded brace inside a method
//!   body is placed by the node walk exactly like one at statement level: a
//!   label's block is [`BraceContext::Statement`];
//! * `{ key: value }` is a `PropertyAssignment`, `{ key }` a
//!   `ShorthandPropertyAssignment`, and a nested literal an
//!   [`SyntaxKind::ObjectExpression`] of its own, so a property value or a
//!   nested literal is [`BraceContext::Expression`].
//!
//! Before the object body was consumed token by token
//! (`parse_object_literal_body`), so a `:`-preceded brace inside a method body
//! had no retained statement context and the index withheld its answer on
//! purpose — the reader failed closed rather than write a property edit on a
//! guess. The structured literal and statement nodes now supply that proof,
//! and the compensation scan that era needed is gone. Type positions and
//! damaged input can still contain braces this index does not place.
//!
//! # What it places, and what stays absent
//!
//! The walk reads exactly the two node kinds the parser builds *on* a `{`:
//! [`SyntaxKind::ObjectExpression`] is an expression group and
//! [`SyntaxKind::BlockStatement`] a statement group. A brace the parser
//! attaches to its owner as a bare `{` token instead — a `switch` body, a
//! nested `function` declaration's body, a class body, a type literal — is
//! modelled by neither and stays absent. The answer therefore does not depend
//! on where the shape sits: a `switch` body is absent inside an object
//! literal's body exactly as it is at statement level.
//!
//! # The ArkUI component body is a third placement
//!
//! An ArkUI component's trailing block (`Column() { … }`) is a
//! [`SyntaxKind::BlockStatement`] the parser builds as a **direct child of the
//! [`SyntaxKind::EtsComponentExpression`]** that owns it (see
//! `crates/arkts/syntax/src/parser/statement.rs`), so the statement arm would
//! place it as an ordinary block. It is not one for the readers that ask what a
//! group **establishes**: the block is the component call's own UI body, not a
//! function-like construct's body and not a plain statement block, and it
//! therefore binds no receiver of its own — `this` inside it is the enclosing
//! component instance's, exactly as `this` in a builder method's arguments is
//!
//! The walk reads that fact off the tree rather than off the call's spelling:
//! the component node's first direct `BlockStatement` child is the trailing
//! block, so the answer holds for every component name, for nested components,
//! and for a `@Builder` invocation alike. A file parsed without the ArkUI DSL
//! feature has no `EtsComponentExpression` node at all, so the placement is
//! unchanged there.
//!
//! The index is total on damaged input: truncated statements still produce the
//! nodes the parser recovers, and an unplaced brace is simply absent from the
//! answer. It answers a **three-way** verdict where the flat run answers two: a
//! `:`-preceded brace is a proven expression, a proven statement, or absent
//! because the CST does not place it. The navigation layer keeps the absent
//! case separate (`ThisGroup::Unknown`) so no reader proves either reading from
//! it, and the rename gate refuses the edits an unplaced group cannot prove.
//! The shapes it places are the reference's: a labelled block, a `case`/
//! `default` block (including one whose case expression contains a ternary
//! colon), a ternary object literal at statement level, a nested or exported
//! literal, a literal nested inside another literal's body, and the statements
//! of a method body — the last of which the flat body could not place before

use super::namespace::NamespaceIndex;
use super::symbol::Namespace;
use crate::syntax::{GreenElement, GreenNode, SyntaxKind, Token, TokenKind};
use crate::text::TextPosition;

/// What the CST proves about a brace group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BraceContext {
    /// The `{` opens an expression-position object literal: a ternary branch,
    /// a property value, an initializer, or a literal nested in another
    /// literal's body.
    Expression,
    /// The `{` opens a statement-position block: a labelled statement's body,
    /// a `case`/`default` clause's body, another statement block, or an object
    /// literal's method body. The module documentation lists the braces the
    /// parser attaches as bare tokens, which stay absent instead.
    Statement,
    /// The `{` opens an ArkUI component's **trailing block**
    /// (`Column() { … }`): the UI body of the
    /// [`EtsComponentExpression`](crate::syntax::SyntaxKind::EtsComponentExpression)
    /// whose direct child it is. The group is a block in the CST, but it is
    /// neither a function-like body nor a statement block for a reader asking
    /// what receiver a group establishes: it binds none, so the enclosing
    /// component instance keeps `this`.
    ComponentBody,
}

/// The brace groups of one parsed file, queried by the opening brace's
/// position.
///
/// A group the CST does not place is absent; see the module documentation for
/// which braces those are.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BraceContextIndex {
    /// `(open offset, context)` pairs, sorted by offset. The offsets are the
    /// opening `{` token's own byte offset, and are unique: one token opens one
    /// group.
    groups: Vec<(u32, BraceContext)>,
}

impl BraceContextIndex {
    /// Accounted bytes this index retains, for the semantic cache's budget
    /// one `(offset, context)` pair per brace group, and nothing
    /// else.
    pub(crate) fn accounted_bytes(&self) -> usize {
        std::mem::size_of::<BraceContextIndex>()
            + crate::analysis::query::allocation(
                self.groups.capacity() * std::mem::size_of::<(u32, BraceContext)>(),
            )
    }

    /// Build the index from a parsed file's CST.
    pub fn build(green: &GreenNode) -> BraceContextIndex {
        let mut groups: Vec<(u32, BraceContext)> = Vec::new();
        // The trailing block of every ArkUI component expression, by the offset
        // of its opening brace: the block is a `BlockStatement` child, so the
        // statement arm below would place it as a plain block; these offsets
        // upgrade that placement to [`BraceContext::ComponentBody`] once the
        // walk is done.
        let mut component_bodies: Vec<u32> = Vec::new();
        let mut offset = 0u32;
        let mut stack = vec![Step::Enter(green.clone())];
        while let Some(step) = stack.pop() {
            match step {
                Step::Enter(node) => {
                    // Only a node the parser built *on* a `{` can place one: the
                    // token itself carries no statement/expression context. Both
                    // node kinds begin with their opening brace, which is the
                    // first token the cursor reaches inside them.
                    match node.kind() {
                        SyntaxKind::ObjectExpression => {
                            groups.push((offset, BraceContext::Expression))
                        }
                        SyntaxKind::BlockStatement => {
                            groups.push((offset, BraceContext::Statement))
                        }
                        SyntaxKind::EtsComponentExpression => {
                            // The component's first direct block child is its
                            // trailing UI body (the call head and its argument
                            // lists are `CallExpression` children, and an
                            // attribute chain after the block holds no block of
                            // its own).
                            let mut at = offset;
                            for child in node.children().iter() {
                                match child {
                                    GreenElement::Node(child)
                                        if child.kind() == SyntaxKind::BlockStatement =>
                                    {
                                        component_bodies.push(at);
                                        break;
                                    }
                                    GreenElement::Node(child) => {
                                        at += u32::from(child.text_len());
                                    }
                                    GreenElement::Token(token) => {
                                        at += u32::from(token.text_len());
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                    for child in node.children().iter().rev() {
                        match child {
                            GreenElement::Node(node) => stack.push(Step::Enter(node)),
                            GreenElement::Token(token) => {
                                stack.push(Step::Token(u32::from(token.text_len())))
                            }
                        }
                    }
                }
                Step::Token(len) => offset += len,
            }
        }
        groups.sort_by_key(|(offset, _)| *offset);
        groups.dedup_by_key(|(offset, _)| *offset);
        component_bodies.sort_unstable();
        for (at, context) in &mut groups {
            if component_bodies.binary_search(at).is_ok() {
                *context = BraceContext::ComponentBody;
            }
        }
        BraceContextIndex { groups }
    }

    /// Necessary syntax conditions of navigation's unplaced-shorthand veto.
    /// A value identifier must occur inside an unplaced colon-preceded brace.
    /// This keeps unmatched and otherwise invalid groups as false positives;
    /// the navigation reader alone decides whether an actual edit must be refused.
    pub(crate) fn may_have_unplaced_value_shorthand(
        &self,
        tokens: &[Token],
        namespaces: &NamespaceIndex,
    ) -> bool {
        let mut groups = Vec::new();
        let mut unknown = 0usize;
        let mut previous = None;
        for token in tokens {
            match token.kind {
                TokenKind::LBrace => {
                    let candidate = previous == Some(TokenKind::Colon)
                        && self.context_at(token.range.start()).is_none();
                    groups.push(candidate);
                    unknown += usize::from(candidate);
                }
                TokenKind::RBrace => {
                    unknown -= usize::from(groups.pop().unwrap_or(false));
                }
                TokenKind::Ident
                    if unknown != 0
                        && namespaces.namespace_at(token.range.start()) == Namespace::Value =>
                {
                    return true;
                }
                _ => {}
            }
            previous = Some(token.kind);
        }
        false
    }

    /// What the CST proves about the brace group whose opening `{` token
    /// starts at `position`: [`None`] when the CST does not place it.
    pub fn context_at(&self, position: TextPosition) -> Option<BraceContext> {
        let offset = u32::from(position);
        let at = self.groups.partition_point(|(at, _)| *at < offset);
        self.groups
            .get(at)
            .filter(|(at, _)| *at == offset)
            .map(|(_, context)| *context)
    }
}

/// One step of [`BraceContextIndex::build`]'s walk. The recursion is explicit
/// for the family's usual reason: the CST nests once per chained token without
/// spending a parser budget unit, so a recursive walk over it can overflow a
/// worker stack on a deep member/call/binary chain.
enum Step {
    Enter(GreenNode),
    /// Advance the cursor over one token's text.
    Token(u32),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::parse;

    /// The context of the brace whose `{` is the `occurrence`-th `{` of the
    /// source.
    fn context_of(source: &str, occurrence: usize) -> Option<BraceContext> {
        let index = BraceContextIndex::build(&parse(source).green);
        let offset = source
            .match_indices('{')
            .nth(occurrence)
            .expect("the occurrence")
            .0 as u32;
        index.context_at(offset.into())
    }

    #[test]
    fn a_label_or_case_block_is_a_statement() {
        assert_eq!(
            context_of("outer: { pick }\n", 0),
            Some(BraceContext::Statement)
        );
        assert_eq!(
            context_of("switch (x) { case 1: { pick } }\n", 1),
            Some(BraceContext::Statement)
        );
        assert_eq!(
            context_of("switch (x) { default: { pick } }\n", 1),
            Some(BraceContext::Statement)
        );
        // The case expression's own ternary colon must not change the answer.
        assert_eq!(
            context_of("switch (x) { case a ? b : c: { pick } }\n", 1),
            Some(BraceContext::Statement)
        );
    }

    #[test]
    fn a_ternary_or_nested_literal_is_an_expression() {
        assert_eq!(
            context_of("const f = flag ? { pick } : { pick };\n", 0),
            Some(BraceContext::Expression)
        );
        assert_eq!(
            context_of("const f = flag ? { pick } : { pick };\n", 1),
            Some(BraceContext::Expression)
        );
        assert_eq!(
            context_of("const o = { inner: { pick } };\n", 1),
            Some(BraceContext::Expression)
        );
        assert_eq!(
            context_of("export const o = { pick };\n", 0),
            Some(BraceContext::Expression)
        );
    }

    #[test]
    fn a_label_in_a_structured_object_method_body_is_a_statement() {
        // `` / (`d73a3b8`) builds structured member nodes for an
        // object literal's body: the method is a `FunctionDeclaration` whose
        // body is a real `BlockStatement`, so `outer:`'s brace is a
        // `BlockStatement` too — a statement block, not a literal, and not an
        // unplaceable shape. Before the body was a flat token run whose
        // statement context the CST did not retain, and the index deliberately
        // withheld this answer; that expectation is gone with the flat body.
        assert_eq!(
            context_of("const o = { m() { outer: { pick } } };\n", 2),
            Some(BraceContext::Statement)
        );
        // The method's own body brace is a statement group as well.
        assert_eq!(
            context_of("const o = { m() { outer: { pick } } };\n", 1),
            Some(BraceContext::Statement)
        );
    }

    #[test]
    fn a_literal_in_a_structured_object_method_body_is_an_expression() {
        // The same structured body makes a literal inside a method body an
        // ordinary nested `ObjectExpression` ( / ), so both the
        // returned literal and the literal nested in it are expressions.
        assert_eq!(
            context_of("const o = { m() { return { inner: { pick } } } };\n", 2),
            Some(BraceContext::Expression)
        );
        assert_eq!(
            context_of("const o = { m() { return { inner: { pick } } } };\n", 3),
            Some(BraceContext::Expression)
        );
    }

    #[test]
    fn a_component_trailing_block_is_a_component_body() {
        // The block the parser hangs off an `EtsComponentExpression` is that
        // component's UI body: it follows the call head the parser completed,
        // not a function signature.
        let source = "struct P {\n  build() {\n    Column() {\n      Text('x');\n    }\n  }\n}\n";
        // A type body's own brace and a method body's brace stay absent (the
        // parser hangs both off their declaration as bare tokens), and the
        // component's block is a component body.
        assert_eq!(context_of(source, 0), None);
        assert_eq!(context_of(source, 1), None);
        assert_eq!(context_of(source, 2), Some(BraceContext::ComponentBody));
        // A nested component's block is a component body of its own.
        let nested = "struct P {\n  build() {\n    Column() {\n      Row() {\n        Text('x');\n      }\n    }\n  }\n}\n";
        assert_eq!(context_of(nested, 2), Some(BraceContext::ComponentBody));
        assert_eq!(context_of(nested, 3), Some(BraceContext::ComponentBody));
        // An attribute chain written after the block does not change it.
        let attributes =
            "struct P {\n  build() {\n    Column() {\n      Text('x');\n    }.width(1);\n  }\n}\n";
        assert_eq!(context_of(attributes, 2), Some(BraceContext::ComponentBody));
        // Shapes *inside* the UI body keep their own placement: a literal is an
        // expression and its method body is a statement block.
        let literal = "struct P {\n  build() {\n    Column() {\n      const o = { m() { return 1; } };\n    }\n  }\n}\n";
        assert_eq!(context_of(literal, 2), Some(BraceContext::ComponentBody));
        assert_eq!(context_of(literal, 3), Some(BraceContext::Expression));
        assert_eq!(context_of(literal, 4), Some(BraceContext::Statement));
        // The gate is the node, not the spelling: the same text parsed as
        // TypeScript has no `EtsComponentExpression` and therefore no component
        // body placement.
        let green =
            crate::syntax::parse_with_config(literal, crate::syntax::ParseConfig::typescript())
                .green;
        let typescript = BraceContextIndex::build(&green);
        let braces = literal
            .match_indices('{')
            .map(|(at, _)| at)
            .collect::<Vec<_>>();
        assert_ne!(
            typescript.context_at((braces[2] as u32).into()),
            Some(BraceContext::ComponentBody),
            "a non-ArkUI parse places no component body"
        );
    }

    #[test]
    fn a_damaged_component_body_is_still_placed() {
        // The parser keeps the component node on truncated input, so the
        // placement survives a file the user is still typing.
        let source = "@Component\nstruct P {\n  build() {\n    Column() {\n      Text('x');\n";
        assert_eq!(context_of(source, 2), Some(BraceContext::ComponentBody));
    }

    #[test]
    fn a_damaged_block_stays_a_statement() {
        assert_eq!(
            context_of("function f() { outer: { pick }\n", 1),
            Some(BraceContext::Statement)
        );
        assert_eq!(
            context_of("function f(x) { switch (x) { case 1: {\n", 2),
            Some(BraceContext::Statement)
        );
    }

    #[test]
    fn a_literal_after_a_call_argument_is_an_expression() {
        // The flat compensation scan made obsolete answered `Statement`
        // here: it read the `)` of `f(x)` across the comma and took the
        // property's nested literal for a function body, and that guess was
        // inserted before the literal's own node, so it won the stable
        // sort/dedup tie-break. The CST's own answer is the literal's.
        assert_eq!(
            context_of("const o = { a: f(x), b: { c } };\n", 1),
            Some(BraceContext::Expression)
        );
        // The same literal without a call before it was already an expression,
        // so the deleted scan was the only reason the two disagreed.
        assert_eq!(
            context_of("const o = { b: { c } };\n", 1),
            Some(BraceContext::Expression)
        );
        assert_eq!(
            context_of("const o = { a: g.h(1), b: { c } };\n", 1),
            Some(BraceContext::Expression)
        );
    }

    #[test]
    fn a_brace_the_node_walk_does_not_model_stays_absent() {
        // A `switch` body, a nested `function` declaration's body and a type
        // literal are attached to their owner as bare `{` tokens rather than as
        // group nodes, so the walk proves nothing about them. The answer must
        // not depend on where the shape sits: the deleted flat scan answered
        // `Statement` for the nested spelling alone.
        assert_eq!(context_of("switch (x) { case 1: { pick } }\n", 0), None);
        assert_eq!(
            context_of(
                "const o = { m() { switch (x) { case 1: { pick } } } };\n",
                2
            ),
            None
        );
        assert_eq!(context_of("function g() { a: { b } }\n", 0), None);
        assert_eq!(
            context_of("const o = { m() { function g() { a: { b } } } };\n", 2),
            None
        );
        assert_eq!(context_of("type T = { a: { b } }\n", 0), None);
        assert_eq!(
            context_of("const o = { m(): { a: { b } } { return 1; } };\n", 1),
            None
        );
        // The blocks those same shapes contain are still placed, so the
        // absence above is the bare token and not a lost walk.
        assert_eq!(
            context_of("switch (x) { case 1: { pick } }\n", 1),
            Some(BraceContext::Statement)
        );
        assert_eq!(
            context_of(
                "const o = { m() { switch (x) { case 1: { pick } } } };\n",
                3
            ),
            Some(BraceContext::Statement)
        );
    }

    #[test]
    fn the_index_is_total_and_deterministic_on_damaged_input() {
        // Every shape here is truncated or damaged: the index must stay total
        // (no panic) and two builds of one tree must agree, so no reader sees
        // order-dependent residue.
        for source in [
            "outer: {",
            "switch (x) { case 1: {",
            "case a ? b : c: { pick }",
            "const o = { m() { outer: { pick } } };",
            "const o = { ...{ a: { b } } };",
            "{{{{",
            "}}}}",
            "type T = { a: { b } };",
            "function f({ a: { b } }) {}",
        ] {
            let green = parse(source).green;
            assert_eq!(
                BraceContextIndex::build(&green),
                BraceContextIndex::build(&green),
                "two builds must agree on {source:?}"
            );
        }
    }
}
