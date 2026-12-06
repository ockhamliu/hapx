//! Definition-only targets written as declaration syntax.
//!
//! A `class` or `function` keyword names the declaration head that follows it.
//! A `return` names the innermost callable node that contains it: named
//! declarations and methods anchor their name token, while an expression
//! callable anchors its complete syntax range because it has no declared name.
//! `export default` anchors the exported expression itself.
//!
//! These are syntax-node answers, not symbol spellings. They stay out of
//! rename and references by crossing only the definition projection.

use super::{
    Navigation, Occurrence, Role,
    tokens::{matching_group_end, member_side_is, receiver_end, token_text},
};
use crate::analysis::module_graph::LoadedModule;
use crate::syntax::green::GreenNode;
use crate::syntax::typed_ast::declarations::{ClassDecl, FunctionDecl, MethodDecl, NodeRef};
use crate::syntax::typed_ast::statements::callables;
use crate::syntax::typed_ast::{AstNode, SourceFile};
use crate::syntax::{Token, TokenKind};
use crate::text::{TextPosition, TextRange};
use std::path::PathBuf;
use std::sync::Arc;

impl Navigation<'_> {
    /// Definition targets for a declaration/control keyword at `position`.
    ///
    /// `None` means the position is not a keyword owned by this reader. A
    /// keyword this reader owns but cannot place answers an empty vector, so a
    /// missing callable or damaged export never falls through to a same-named
    /// lexical symbol.
    pub(crate) fn keyword_definition_occurrences(
        &self,
        uri: &str,
        offset: TextPosition,
    ) -> Option<Vec<Occurrence>> {
        let file = self.graph.load_uri(uri)?;
        let tokens = self.tokens(&file);
        let index = tokens
            .iter()
            .position(|token| token.range.start() <= offset && offset < token.range.end())?;
        let token = &tokens[index];
        if token.kind != TokenKind::Ident {
            return None;
        }
        let text = file.document.text();
        let word = token_text(text, token.range);
        if !matches!(word, "class" | "function" | "export" | "default" | "return") {
            return None;
        }
        let Some(parsed) = self
            .snapshot
            .file_id_for_path(&file.path)
            .and_then(|file_id| self.snapshot.parse_id(file_id))
        else {
            return Some(Vec::new());
        };
        let root = &parsed.output.green;
        let target = match word {
            "class" => containing_node(root, token.range.start())
                .and_then(ClassDecl::cast)
                .and_then(|declaration| declaration.name())
                .map(|name| name.range()),
            "function" => containing_node(root, token.range.start())
                .and_then(FunctionDecl::cast)
                .and_then(|declaration| declaration.name())
                .map(|name| name.range()),
            "export" | "default" => exported_expression_range(root, token.range.start()),
            "return" => enclosing_callable_range(root, token.range.start()),
            _ => return None,
        };
        Some(
            target
                .map(|range| {
                    vec![Occurrence {
                        uri: file.uri.clone(),
                        range,
                        role: Role::Declaration,
                        renamable: false,
                        text: word.to_string(),
                        edit: super::EditShape::Plain,
                    }]
                })
                .unwrap_or_default(),
        )
    }

    pub(super) fn arrow_value_call_target(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        index: usize,
        name: &str,
    ) -> Option<(PathBuf, TextRange)> {
        if tokens.get(index + 1)?.kind != TokenKind::LParen {
            return None;
        }
        let receiver = receiver_end(index)?;
        let bodies = self.receiver_type_bodies_in_file(file, tokens, receiver, 0)?;
        let [(body, side)] = bodies.as_slice() else {
            return None;
        };
        let text = file.document.text();
        let member = body
            .children
            .iter()
            .find(|member| member.name == name && member_side_is(tokens, text, member, *side))?;
        let name_index = tokens
            .iter()
            .position(|token| token.range == member.name_range)?;
        if tokens.get(name_index + 1)?.kind != TokenKind::Eq {
            return None;
        }
        let mut start = name_index + 2;
        if tokens.get(start).is_some_and(|token| {
            token.kind == TokenKind::Ident && token_text(text, token.range) == "async"
        }) {
            start += 1;
        }
        let arrow = match tokens.get(start)?.kind {
            TokenKind::LParen => matching_group_end(tokens, start)? + 1,
            TokenKind::Ident | TokenKind::Lt => tokens[start..]
                .iter()
                .position(|token| token.kind == TokenKind::Arrow)
                .map(|offset| start + offset)?,
            _ => return None,
        };
        if tokens.get(arrow)?.kind != TokenKind::Arrow {
            return None;
        }
        let expression_start = tokens.get(start)?.range.start();
        let expression_end = match tokens.get(arrow + 1)?.kind {
            TokenKind::LBrace => tokens[matching_group_end(tokens, arrow + 1)?].range.end(),
            _ => tokens
                .iter()
                .skip(arrow + 1)
                .take_while(|token| !matches!(token.kind, TokenKind::Semi | TokenKind::Comma))
                .last()?
                .range
                .end(),
        };
        Some((
            file.path.clone(),
            TextRange::new(expression_start, expression_end),
        ))
    }
}

fn containing_node(root: &GreenNode, offset: TextPosition) -> Option<NodeRef> {
    let mut current = NodeRef::new(root, TextPosition::default());
    loop {
        let Some(child) = current
            .children()
            .find(|child| child.range().contains(offset))
        else {
            return Some(current);
        };
        current = child;
    }
}

fn exported_expression_range(root: &GreenNode, offset: TextPosition) -> Option<TextRange> {
    let file = SourceFile::cast(root)?;
    let export = file
        .anonymous_default_exports()
        .into_iter()
        .find(|export| export.range().contains(offset))?;
    Some(
        export
            .identifier()
            .map_or_else(|| export.range(), |identifier| identifier.range()),
    )
}

fn enclosing_callable_range(root: &GreenNode, offset: TextPosition) -> Option<TextRange> {
    let callable = callables(root)
        .into_iter()
        .filter(|callable| callable.range().contains(offset))
        .min_by_key(|callable| {
            let range = callable.range();
            usize::from(range.end()).saturating_sub(usize::from(range.start()))
        })?;
    let node = callable.node();
    if let Some(function) = FunctionDecl::cast(node.clone()) {
        return Some(function.name_range());
    }
    if let Some(method) = MethodDecl::cast(node) {
        return method.name().map(|name| name.range());
    }
    Some(callable.range())
}
