//! Document symbols (design §15 M1).
//!
//! The binder owns declarations at every scope. The outline additionally
//! exposes expression members the reference presents as symbols: object
//! properties, anonymous call callbacks, catch bindings, re-exports and ArkUI
//! struct constructors. Those are read from the same lossless syntax tree and
//! projected into one range-based tree.

use std::collections::HashMap;

use super::lsp_projection::to_lsp_range;
use crate::analysis::scope::Scope;
use crate::analysis::semantics::Semantics;
use crate::analysis::snapshot::AnalysisSnapshot;
use crate::analysis::symbol::{Symbol, SymbolKind};
use crate::syntax::SyntaxKind;
use crate::syntax::green::{GreenElement, GreenNode};
use crate::syntax::lexer::TokenKind;
use crate::syntax::tree::significant_tokens;
use crate::syntax::typed_ast::BindingPattern;
use crate::syntax::typed_ast::declarations::NodeRef;
use crate::text::TextPosition;
use crate::text::TextRange;
use crate::text::document::Document;

/// LSP document symbols for `uri`, in source order.
///
/// `None` when the document is not open or has no outline entries. Source
/// documents with parse errors still produce the recovered outline.
pub fn document_symbols(
    snapshot: &AnalysisSnapshot,
    uri: &str,
) -> Option<Vec<lsp_types::DocumentSymbol>> {
    let doc = snapshot.document(uri)?;
    let path = crate::text::uri_to_path(uri)?;
    let file_id = snapshot.file_id_for_path(&path);

    let Some(parsed) = file_id.and_then(|file_id| snapshot.parse_id(file_id)) else {
        if crate::features::config::document_kind(uri).is_source() {
            return None;
        }
        // Configuration documents do not have the source parse identity. Their
        // compatibility parse contributes no source declarations today.
        let scope = Semantics::detached_scope(doc.text());
        if scope.symbols.is_empty() {
            return None;
        }
        let entries = OutlineBuilder::default().build_without_syntax(&scope);
        return render_tree(doc, entries);
    };

    let scope = snapshot.binder_scope_of(&parsed);
    let tokens = outline_tokens(&parsed.output.green);
    let entries = OutlineBuilder::new(&parsed.output.green, &tokens, doc.text()).build(&scope);
    render_tree(doc, entries)
}

#[derive(Debug, Clone)]
struct OutlineToken {
    kind: TokenKind,
    text: String,
    range: TextRange,
}

fn outline_tokens(root: &GreenNode) -> Vec<OutlineToken> {
    significant_tokens(root, TextPosition::default())
        .into_iter()
        .map(|(token, range)| OutlineToken {
            kind: match token.kind() {
                SyntaxKind::Token(kind) => kind,
                _ => unreachable!("significant syntax tokens carry token kinds"),
            },
            text: token.text().to_string(),
            range,
        })
        .collect()
}

#[derive(Debug, Clone)]
struct OutlineEntry {
    name: String,
    detail: &'static str,
    kind: lsp_types::SymbolKind,
    range: TextRange,
    selection_range: TextRange,
    forced_parent: Option<TextRange>,
}

#[derive(Debug, Clone)]
struct TypeCandidate {
    range: TextRange,
    is_struct: bool,
    has_constructor: bool,
}

#[derive(Debug, Clone, Default)]
struct ArrowContext {
    property: Option<PropertyKey>,
    binding_declaration: bool,
    assignment: Option<Assignment>,
    extend_instance: Option<String>,
}

#[derive(Debug, Clone)]
struct Assignment {
    name: String,
    name_range: TextRange,
    range: TextRange,
}

#[derive(Debug, Clone)]
struct PropertyKey {
    name: String,
    range: TextRange,
}

#[derive(Debug, Clone)]
struct ArrowCandidate {
    range: TextRange,
    context: ArrowContext,
}

#[derive(Debug, Clone)]
struct ScannedProperty {
    key: PropertyKey,
    range: TextRange,
}

#[derive(Debug, Clone)]
struct CallFrame {
    callee: Option<String>,
    is_new: bool,
    strings: Vec<String>,
    square_depth: usize,
    brace_depth: usize,
}

#[derive(Debug, Clone)]
struct CallbackLookup {
    name: Option<String>,
    wrapped: bool,
}

#[derive(Default)]
struct OutlineBuilder<'a> {
    root: Option<&'a GreenNode>,
    tokens: Option<&'a [OutlineToken]>,
    source: Option<&'a str>,
    entries: Vec<OutlineEntry>,
    types: Vec<TypeCandidate>,
}

impl<'a> OutlineBuilder<'a> {
    fn new(root: &'a GreenNode, tokens: &'a [OutlineToken], source: &'a str) -> Self {
        Self {
            root: Some(root),
            tokens: Some(tokens),
            source: Some(source),
            entries: Vec::new(),
            types: Vec::new(),
        }
    }

    fn build(mut self, scope: &Scope) -> Vec<OutlineEntry> {
        self.collect_scope(scope);
        if let (Some(root), Some(tokens), Some(source)) = (self.root, self.tokens, self.source) {
            let mut arrows = Vec::new();
            let mut properties = Vec::new();
            let mut catches = Vec::new();
            collect_syntax(
                root,
                TextPosition::default(),
                ArrowContext::default(),
                &mut arrows,
                &mut properties,
                &mut catches,
                tokens,
            );
            let lookups = callback_lookups(tokens, &arrows, source);
            self.collect_callbacks(&arrows, &lookups);
            self.collect_properties(&properties, &arrows, &lookups);
            self.collect_catch_bindings(&catches, tokens);
            self.collect_reexports(tokens);
            self.collect_implicit_constructors(tokens);
        }
        self.finish()
    }

    fn build_without_syntax(mut self, scope: &Scope) -> Vec<OutlineEntry> {
        self.collect_scope(scope);
        self.finish()
    }

    fn collect_scope(&mut self, scope: &Scope) {
        self.collect_symbols(&scope.symbols, None);
        for child in &scope.child_scopes {
            self.collect_scope(child);
        }
    }

    fn collect_symbols(&mut self, symbols: &[Symbol], parent_kind: Option<SymbolKind>) {
        for symbol in symbols {
            if matches!(
                symbol.kind,
                SymbolKind::Parameter | SymbolKind::TypeParameter
            ) {
                continue;
            }

            let constructor = is_constructor(symbol, parent_kind);
            let selection_range = if constructor {
                symbol.range
            } else {
                symbol_selection_range(symbol, self.tokens.unwrap_or_default())
            };
            let (kind, detail) = if constructor {
                (lsp_types::SymbolKind::VARIABLE, "variable")
            } else {
                symbol_projection(symbol.kind, parent_kind)
            };
            self.insert(OutlineEntry {
                name: symbol.name.clone(),
                detail,
                kind,
                range: symbol.range,
                selection_range,
                forced_parent: None,
            });

            if matches!(symbol.kind, SymbolKind::Class | SymbolKind::Struct) {
                let has_constructor = symbol
                    .children
                    .iter()
                    .any(|child| is_constructor(child, Some(symbol.kind)));
                self.types.push(TypeCandidate {
                    range: symbol.range,
                    is_struct: symbol.kind == SymbolKind::Struct,
                    has_constructor,
                });
            }

            self.collect_symbols(&symbol.children, Some(symbol.kind));
        }
    }

    fn collect_callbacks(&mut self, arrows: &[ArrowCandidate], lookups: &[CallbackLookup]) {
        for (arrow, lookup) in arrows.iter().zip(lookups) {
            let context = &arrow.context;
            let direct_property = context.property.is_some() && !lookup.wrapped;
            if direct_property {
                continue;
            }
            let name = if lookup.wrapped {
                (!context.binding_declaration).then(|| "<function>".to_string())
            } else if let Some(name) = lookup.name.as_ref() {
                Some(name.clone())
            } else if context.binding_declaration {
                None
            } else if let Some(assignment) = context.assignment.as_ref() {
                Some(assignment.name.clone())
            } else if context.property.is_some() {
                None
            } else {
                Some("<function>".to_string())
            };
            let Some(mut name) = name else {
                continue;
            };
            let (range, selection_range) = context
                .assignment
                .as_ref()
                .map_or((arrow.range, arrow.range), |assignment| {
                    (assignment.range, assignment.name_range)
                });
            if let Some(instance) = context.extend_instance.as_ref()
                && !name.starts_with(instance)
                && name.ends_with("() callback")
            {
                name = format!("{instance}.{name}");
            }
            self.insert(OutlineEntry {
                name,
                detail: "function",
                kind: lsp_types::SymbolKind::FUNCTION,
                range,
                selection_range,
                forced_parent: None,
            });
        }
    }

    fn collect_properties(
        &mut self,
        properties: &[ScannedProperty],
        arrows: &[ArrowCandidate],
        lookups: &[CallbackLookup],
    ) {
        let direct_arrow_starts: Vec<u32> = arrows
            .iter()
            .zip(lookups)
            .filter(|(arrow, lookup)| arrow.context.property.is_some() && !lookup.wrapped)
            .filter_map(|(arrow, _)| {
                arrow
                    .context
                    .property
                    .as_ref()
                    .map(|property| u32::from(property.range.start()))
            })
            .collect();
        for property in properties {
            let method = direct_arrow_starts.contains(&u32::from(property.key.range.start()));
            self.insert(OutlineEntry {
                name: property.key.name.clone(),
                detail: if method { "method" } else { "field" },
                kind: if method {
                    lsp_types::SymbolKind::METHOD
                } else {
                    lsp_types::SymbolKind::FIELD
                },
                range: property.range,
                selection_range: property.key.range,
                forced_parent: None,
            });
        }
    }

    fn collect_catch_bindings(
        &mut self,
        catches: &[(TextRange, BindingPattern)],
        tokens: &[OutlineToken],
    ) {
        for (clause, pattern) in catches {
            let Some(open) = tokens.iter().find(|token| {
                clause.contains_range(token.range) && token.kind == TokenKind::LParen
            }) else {
                continue;
            };
            for leaf in pattern.leaves() {
                let binding_range = leaf.range();
                self.insert(OutlineEntry {
                    name: leaf.text().to_string(),
                    detail: "variable",
                    kind: lsp_types::SymbolKind::VARIABLE,
                    range: TextRange::new(open.range.start(), binding_range.end()),
                    selection_range: binding_range,
                    forced_parent: None,
                });
            }
        }
    }

    fn collect_reexports(&mut self, tokens: &[OutlineToken]) {
        for index in 0..tokens.len() {
            if tokens[index].text != "export" {
                continue;
            }
            let Some(next) = tokens.get(index + 1) else {
                continue;
            };
            if next.kind == TokenKind::LBrace {
                let Some(close) = (index + 2..tokens.len())
                    .find(|candidate| tokens[*candidate].kind == TokenKind::RBrace)
                else {
                    continue;
                };
                let declaration =
                    TextRange::new(tokens[index].range.start(), tokens[close].range.end());
                let mut member = Vec::new();
                for token in &tokens[index + 2..close] {
                    if token.kind == TokenKind::Comma {
                        self.add_reexport_name(&member, declaration);
                        member.clear();
                    } else {
                        member.push(token);
                    }
                }
                self.add_reexport_name(&member, declaration);
            } else if next.text == "default" {
                let end = self
                    .source
                    .and_then(|source| default_export_end(source, next.range.start(), tokens))
                    .unwrap_or(next.range.end());
                let range = TextRange::new(tokens[index].range.start(), end);
                self.insert(OutlineEntry {
                    name: "default".to_string(),
                    detail: "variable",
                    kind: lsp_types::SymbolKind::VARIABLE,
                    range,
                    selection_range: range,
                    forced_parent: None,
                });
            }
        }
    }

    fn add_reexport_name(&mut self, member: &[&OutlineToken], declaration: TextRange) {
        let identifiers: Vec<&OutlineToken> = member
            .iter()
            .copied()
            .filter(|token| matches!(token.kind, TokenKind::Ident | TokenKind::String))
            .filter(|token| token.text != "type")
            .collect();
        let Some(name) = identifiers.last() else {
            return;
        };
        self.insert(OutlineEntry {
            name: name.text.trim_matches(['\'', '"']).to_string(),
            detail: "variable",
            kind: lsp_types::SymbolKind::VARIABLE,
            range: declaration,
            selection_range: name.range,
            forced_parent: None,
        });
    }

    fn collect_implicit_constructors(&mut self, tokens: &[OutlineToken]) {
        let types = self.types.clone();
        for candidate in types {
            if candidate.has_constructor || !candidate.is_struct {
                continue;
            }
            let previous_end = tokens
                .partition_point(|token| token.range.end() <= candidate.range.start())
                .checked_sub(1)
                .and_then(|index| tokens.get(index))
                .map_or(TextPosition::default(), |token| token.range.end());
            let selection = TextRange::empty(previous_end);
            self.insert(OutlineEntry {
                name: "constructor".to_string(),
                detail: "variable",
                kind: lsp_types::SymbolKind::VARIABLE,
                range: selection,
                selection_range: selection,
                forced_parent: Some(candidate.range),
            });
        }
    }

    fn insert(&mut self, mut entry: OutlineEntry) {
        let key = (entry.name.clone(), u32::from(entry.selection_range.start()));
        if let Some(existing) = self.entries.iter_mut().find(|existing| {
            existing.name == key.0 && u32::from(existing.selection_range.start()) == key.1
        }) {
            if entry.kind == lsp_types::SymbolKind::METHOD
                && existing.kind != lsp_types::SymbolKind::METHOD
            {
                *existing = entry;
            } else if entry.range.len() > existing.range.len() {
                existing.range = entry.range;
                existing.forced_parent = entry.forced_parent.take();
            }
            return;
        }
        self.entries.push(entry);
    }

    fn finish(mut self) -> Vec<OutlineEntry> {
        self.entries.sort_by(|left, right| {
            left.range
                .start()
                .cmp(&right.range.start())
                .then_with(|| right.range.end().cmp(&left.range.end()))
                .then_with(|| left.name.cmp(&right.name))
        });
        self.entries
    }
}

fn collect_syntax(
    node: &GreenNode,
    start: TextPosition,
    context: ArrowContext,
    arrows: &mut Vec<ArrowCandidate>,
    properties: &mut Vec<ScannedProperty>,
    catches: &mut Vec<(TextRange, BindingPattern)>,
    tokens: &[OutlineToken],
) {
    let mut pending = vec![(node.clone(), start, context, None)];
    while let Some((node, start, context, catch_range)) = pending.pop() {
        if let Some(catch_range) = catch_range
            && let Some(pattern) = BindingPattern::at(NodeRef::new(&node, start))
        {
            catches.push((catch_range, pattern));
        }
        let range = TextRange::new(start, start + node.text_len());
        if node.kind() == SyntaxKind::ObjectExpression {
            scan_object(range, properties, tokens);
        }
        if node.kind() == SyntaxKind::ArrowFunctionExpression {
            arrows.push(ArrowCandidate {
                range,
                context: context.clone(),
            });
        }

        let mut next = context;
        if node.kind() == SyntaxKind::PropertyAssignment {
            next.property = first_token_in(range, tokens).map(|token| PropertyKey {
                name: token.text.clone(),
                range: token.range,
            });
        }
        if matches!(
            node.kind(),
            SyntaxKind::VariableDeclarator | SyntaxKind::FieldDeclaration
        ) {
            next.binding_declaration = true;
        }
        let callable = matches!(
            node.kind(),
            SyntaxKind::ArrowFunctionExpression
                | SyntaxKind::FunctionExpression
                | SyntaxKind::FunctionDeclaration
        );
        let extend_instance = if node.kind() == SyntaxKind::FunctionDeclaration {
            extend_instance(range, tokens)
        } else {
            next.extend_instance.clone()
        };
        if callable {
            next = ArrowContext {
                extend_instance,
                ..ArrowContext::default()
            };
        }

        let direct_assignment = if node.kind() == SyntaxKind::AssignmentExpression {
            assignment(range, tokens)
        } else {
            None
        };
        let mut offset = range.end();
        let catch_range = (node.kind() == SyntaxKind::CatchClause).then_some(range);
        for child in node.children().iter().rev() {
            offset -= child.text_len();
            if let GreenElement::Node(child) = child {
                let mut child_context = next.clone();
                if node.kind() == SyntaxKind::AssignmentExpression
                    && child.kind() == SyntaxKind::ArrowFunctionExpression
                {
                    child_context.assignment = direct_assignment.clone();
                }
                pending.push((child, offset, child_context, catch_range));
            }
        }
    }
}

fn scan_object(range: TextRange, properties: &mut Vec<ScannedProperty>, tokens: &[OutlineToken]) {
    let begin = tokens.partition_point(|token| token.range.start() < range.start());
    let end = tokens.partition_point(|token| token.range.start() < range.end());
    let mut depth = 0usize;
    let mut paren_depth = 0usize;
    let mut square_depth = 0usize;
    let mut member_start = false;
    let mut member: Option<(PropertyKey, TextPosition)> = None;

    for index in begin..end {
        let token = &tokens[index];
        match token.kind {
            TokenKind::LBrace => {
                if depth == 0 {
                    member_start = true;
                }
                depth += 1;
            }
            TokenKind::RBrace => {
                if depth == 1
                    && let Some((key, last_end)) = member.take()
                {
                    let key_start = key.range.start();
                    properties.push(ScannedProperty {
                        key,
                        range: TextRange::new(key_start, last_end),
                    });
                }
                depth = depth.saturating_sub(1);
                if depth == 1
                    && let Some((_, last_end)) = member.as_mut()
                {
                    *last_end = token.range.end();
                }
            }
            TokenKind::Comma if depth == 1 => {
                if square_depth != 0 || paren_depth != 0 {
                    continue;
                }
                if let Some((key, last_end)) = member.take() {
                    let key_start = key.range.start();
                    properties.push(ScannedProperty {
                        key,
                        range: TextRange::new(key_start, last_end),
                    });
                }
                member_start = true;
            }
            TokenKind::LBracket => {
                square_depth += 1;
            }
            TokenKind::RBracket => {
                square_depth = square_depth.saturating_sub(1);
            }
            TokenKind::LParen => {
                paren_depth += 1;
            }
            TokenKind::RParen => {
                paren_depth = paren_depth.saturating_sub(1);
            }
            _ if depth == 1 => {
                if square_depth == 0 && paren_depth == 0 && member.is_none() && member_start {
                    let next_kind = tokens.get(index + 1).map(|next| next.kind);
                    let key_kind = matches!(
                        token.kind,
                        TokenKind::Ident
                            | TokenKind::PrivateIdent
                            | TokenKind::String
                            | TokenKind::Number
                    );
                    let member_shape = matches!(
                        next_kind,
                        Some(
                            TokenKind::Colon | TokenKind::Comma | TokenKind::RBrace | TokenKind::Eq
                        )
                    );
                    if key_kind && member_shape {
                        member = Some((
                            PropertyKey {
                                name: token.text.clone(),
                                range: token.range,
                            },
                            token.range.end(),
                        ));
                        member_start = false;
                    } else {
                        member_start = false;
                    }
                }
                if let Some((_, last_end)) = member.as_mut() {
                    *last_end = token.range.end();
                }
            }
            _ => {}
        }
    }
}

fn is_constructor(symbol: &Symbol, parent_kind: Option<SymbolKind>) -> bool {
    symbol.name == "constructor"
        && matches!(parent_kind, Some(SymbolKind::Class | SymbolKind::Struct))
}

fn symbol_projection(
    kind: SymbolKind,
    parent_kind: Option<SymbolKind>,
) -> (lsp_types::SymbolKind, &'static str) {
    if kind == SymbolKind::Function
        && matches!(
            parent_kind,
            Some(
                SymbolKind::Class
                    | SymbolKind::Struct
                    | SymbolKind::Interface
                    | SymbolKind::Annotation
                    | SymbolKind::Field
                    | SymbolKind::Const
                    | SymbolKind::Let
                    | SymbolKind::Var
            )
        )
    {
        return (lsp_types::SymbolKind::METHOD, "method");
    }
    match kind {
        SymbolKind::Function => (lsp_types::SymbolKind::FUNCTION, "function"),
        SymbolKind::Class => (lsp_types::SymbolKind::CLASS, "class"),
        SymbolKind::Struct => (lsp_types::SymbolKind::STRUCT, "struct"),
        SymbolKind::Interface => (lsp_types::SymbolKind::INTERFACE, "interface"),
        SymbolKind::Annotation => (lsp_types::SymbolKind::INTERFACE, "annotation"),
        SymbolKind::Enum => (lsp_types::SymbolKind::ENUM, "enum"),
        SymbolKind::EnumMember => (lsp_types::SymbolKind::ENUM_MEMBER, "enum member"),
        SymbolKind::Field => (lsp_types::SymbolKind::FIELD, "field"),
        SymbolKind::Const | SymbolKind::Let | SymbolKind::Var | SymbolKind::Import => {
            (lsp_types::SymbolKind::VARIABLE, "variable")
        }
        SymbolKind::TypeAlias | SymbolKind::TypeParameter => {
            (lsp_types::SymbolKind::TYPE_PARAMETER, "type")
        }
        SymbolKind::Namespace | SymbolKind::Module => {
            (lsp_types::SymbolKind::NAMESPACE, "namespace")
        }
        SymbolKind::Parameter => (lsp_types::SymbolKind::VARIABLE, "parameter"),
    }
}

fn first_token_in(range: TextRange, tokens: &[OutlineToken]) -> Option<&OutlineToken> {
    tokens
        .iter()
        .find(|token| range.contains_range(token.range))
}

fn symbol_selection_range(symbol: &Symbol, tokens: &[OutlineToken]) -> TextRange {
    if symbol.range.contains_range(symbol.name_range) {
        return symbol.name_range;
    }
    tokens
        .iter()
        .find(|token| {
            symbol.range.contains_range(token.range)
                && matches!(token.kind, TokenKind::Ident | TokenKind::PrivateIdent)
                && token.text == symbol.name
        })
        .map_or(symbol.name_range, |token| token.range)
}

fn assignment(range: TextRange, tokens: &[OutlineToken]) -> Option<Assignment> {
    let tokens: Vec<&OutlineToken> = tokens
        .iter()
        .filter(|token| range.contains_range(token.range))
        .collect();
    let equals = tokens
        .iter()
        .position(|token| token.kind == TokenKind::Eq)?;
    tokens[..equals]
        .iter()
        .rev()
        .find(|token| matches!(token.kind, TokenKind::Ident | TokenKind::PrivateIdent))
        .map(|token| Assignment {
            name: token.text.clone(),
            name_range: token.range,
            range,
        })
}

fn default_export_end(
    source: &str,
    start: TextPosition,
    tokens: &[OutlineToken],
) -> Option<TextPosition> {
    let start = usize::from(start);
    let line = source.get(start..)?;
    let line_end = line.find(['\r', '\n']).unwrap_or(line.len());
    let statement = line.get(..line_end)?.trim_end();
    let start_position = TextPosition::new(u32::try_from(start).ok()?);
    let absolute_line_end = TextPosition::new(u32::try_from(start + line_end).ok()?);
    let semicolon = tokens
        .iter()
        .find(|token| {
            token.kind == TokenKind::Semi
                && token.range.start() >= start_position
                && token.range.start() < absolute_line_end
        })
        .map(|token| usize::from(token.range.end()) - start);
    let end = semicolon.unwrap_or(statement.len());
    Some(TextPosition::new(u32::try_from(start + end).ok()?))
}

fn extend_instance(range: TextRange, tokens: &[OutlineToken]) -> Option<String> {
    let tokens: Vec<&OutlineToken> = tokens
        .iter()
        .filter(|token| range.contains_range(token.range))
        .take_while(|token| token.text != "function")
        .collect();
    let extend = tokens.iter().position(|token| token.text == "Extend")?;
    if tokens.get(extend + 1)?.kind != TokenKind::LParen {
        return None;
    }
    tokens
        .get(extend + 2)
        .filter(|token| matches!(token.kind, TokenKind::Ident | TokenKind::String))
        .map(|token| format!("{}Instance", token.text.trim_matches(['\'', '"'])))
}

fn callee_before(tokens: &[OutlineToken], open: usize) -> Option<(String, bool)> {
    let previous = tokens.get(open.checked_sub(1)?)?;
    if !matches!(previous.kind, TokenKind::Ident | TokenKind::PrivateIdent) {
        return None;
    }
    let mut start = open - 1;
    let mut callee = previous.text.clone();
    while start >= 2
        && matches!(
            tokens[start - 1].kind,
            TokenKind::Dot | TokenKind::QuestionDot
        )
        && matches!(
            tokens[start - 2].kind,
            TokenKind::Ident | TokenKind::PrivateIdent
        )
    {
        callee = format!("{}.{}", tokens[start - 2].text, callee);
        start -= 2;
    }
    let member_call = start >= 2
        && start - 1 < tokens.len()
        && matches!(
            tokens[start - 1].kind,
            TokenKind::Dot | TokenKind::QuestionDot
        );
    if tokens
        .get(start.saturating_sub(1))
        .is_some_and(|token| token.text == "function")
        || (!member_call && is_control_keyword(&tokens[start].text))
    {
        return None;
    }
    let is_new = start
        .checked_sub(1)
        .and_then(|index| tokens.get(index))
        .is_some_and(|token| token.text == "new");
    Some((
        callee
            .strip_prefix("this.")
            .or_else(|| callee.strip_prefix("$$this."))
            .unwrap_or(&callee)
            .to_string(),
        is_new,
    ))
}

fn is_control_keyword(text: &str) -> bool {
    matches!(
        text,
        "catch" | "do" | "for" | "if" | "return" | "switch" | "throw" | "while" | "with"
    )
}

fn callback_lookups(
    tokens: &[OutlineToken],
    arrows: &[ArrowCandidate],
    source: &str,
) -> Vec<CallbackLookup> {
    let mut output = Vec::with_capacity(arrows.len());
    let mut cursor = 0usize;
    let mut stack: Vec<CallFrame> = Vec::new();
    for arrow in arrows {
        while cursor < tokens.len() && tokens[cursor].range.start() <= arrow.range.start() {
            let token = &tokens[cursor];
            match token.kind {
                TokenKind::LParen => {
                    let (callee, is_new) = callee_before(tokens, cursor)
                        .map_or((None, false), |(callee, is_new)| (Some(callee), is_new));
                    stack.push(CallFrame {
                        callee,
                        is_new,
                        strings: Vec::new(),
                        square_depth: 0,
                        brace_depth: 0,
                    });
                }
                TokenKind::RParen => {
                    stack.pop();
                }
                TokenKind::LBracket => {
                    if let Some(frame) = stack.last_mut() {
                        frame.square_depth += 1;
                    }
                }
                TokenKind::RBracket => {
                    if let Some(frame) = stack.last_mut() {
                        frame.square_depth = frame.square_depth.saturating_sub(1);
                    }
                }
                TokenKind::LBrace => {
                    if let Some(frame) = stack.last_mut() {
                        frame.brace_depth += 1;
                    }
                }
                TokenKind::RBrace => {
                    if let Some(frame) = stack.last_mut() {
                        frame.brace_depth = frame.brace_depth.saturating_sub(1);
                    }
                }
                TokenKind::String => {
                    if let Some(frame) = stack.last_mut()
                        && frame.square_depth == 0
                        && frame.brace_depth == 0
                    {
                        frame.strings.push(token.text.clone());
                    }
                }
                _ => {}
            }
            cursor += 1;
        }

        let nearest_call = stack.iter().rposition(|frame| frame.callee.is_some());
        let frames_after_call = nearest_call.map_or(stack.len(), |index| stack.len() - index - 1);
        let own_parameter_frame = usize::from(
            source
                .as_bytes()
                .get(usize::from(arrow.range.start()))
                .is_some_and(|byte| *byte == b'('),
        );
        let wrapped = frames_after_call.saturating_sub(own_parameter_frame) > 0;

        let call = nearest_call.and_then(|index| stack.get(index));
        let name = if wrapped {
            Some("<function>".to_string())
        } else {
            call.map(|frame| {
                if frame.is_new {
                    "<function>".to_string()
                } else if let Some(argument) = frame.strings.last() {
                    format!(
                        "{}({}) callback",
                        frame.callee.as_deref().unwrap_or(""),
                        argument
                    )
                } else {
                    format!("{}() callback", frame.callee.as_deref().unwrap_or(""))
                }
            })
        };
        output.push(CallbackLookup { name, wrapped });
    }
    output
}

fn render_tree(
    doc: &Document,
    entries: Vec<OutlineEntry>,
) -> Option<Vec<lsp_types::DocumentSymbol>> {
    if entries.is_empty() {
        return None;
    }

    let mut forced_parents = HashMap::new();
    for (index, entry) in entries.iter().enumerate() {
        if let Some(parent) = entry.forced_parent {
            forced_parents.insert(index, parent);
        }
    }

    let mut children: Vec<Vec<usize>> = vec![Vec::new(); entries.len()];
    let mut roots = Vec::new();
    let mut stack: Vec<usize> = Vec::new();
    for index in 0..entries.len() {
        if entries[index].forced_parent.is_some() {
            continue;
        }
        while stack
            .last()
            .is_some_and(|parent| !entries[*parent].range.contains_range(entries[index].range))
        {
            stack.pop();
        }
        if let Some(parent) = stack.last().copied() {
            children[parent].push(index);
        } else {
            roots.push(index);
        }
        stack.push(index);
    }
    for (index, parent_range) in forced_parents {
        let Some(parent) = entries
            .iter()
            .position(|entry| entry.range == parent_range && entry.name != entries[index].name)
        else {
            roots.push(index);
            continue;
        };
        children[parent].push(index);
    }

    for bucket in &mut children {
        bucket.sort_by_key(|index| {
            (
                entries[*index].selection_range.start(),
                std::cmp::Reverse(entries[*index].selection_range.end()),
            )
        });
    }
    roots.sort_by_key(|index| {
        (
            entries[*index].selection_range.start(),
            std::cmp::Reverse(entries[*index].selection_range.end()),
        )
    });

    fn normalized_range(
        entries: &[OutlineEntry],
        children: &[Vec<usize>],
        index: usize,
        memo: &mut [Option<TextRange>],
    ) -> TextRange {
        if let Some(range) = memo[index] {
            return range;
        }
        let mut range = entries[index].range.cover(entries[index].selection_range);
        for child in &children[index] {
            range = range.cover(normalized_range(entries, children, *child, memo));
        }
        memo[index] = Some(range);
        range
    }

    let mut memo = vec![None; entries.len()];
    let ranges: Vec<TextRange> = (0..entries.len())
        .map(|index| normalized_range(&entries, &children, index, &mut memo))
        .collect();

    fn convert(
        doc: &Document,
        entries: &[OutlineEntry],
        children: &[Vec<usize>],
        ranges: &[TextRange],
        index: usize,
    ) -> lsp_types::DocumentSymbol {
        let entry = &entries[index];
        let child_symbols: Vec<lsp_types::DocumentSymbol> = children[index]
            .iter()
            .map(|child| convert(doc, entries, children, ranges, *child))
            .collect();
        lsp_types::DocumentSymbol {
            name: entry.name.clone(),
            detail: Some(entry.detail.to_string()),
            kind: entry.kind,
            tags: None,
            #[expect(
                deprecated,
                reason = "lsp-types 0.97 requires the deprecated `deprecated` field when constructing DocumentSymbol; it is intentionally None"
            )]
            deprecated: None,
            range: to_lsp_range(doc, ranges[index]),
            selection_range: to_lsp_range(doc, entry.selection_range),
            children: (!child_symbols.is_empty()).then_some(child_symbols),
        }
    }

    Some(
        roots
            .into_iter()
            .map(|index| convert(doc, &entries, &children, &ranges, index))
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constructor_selection_is_contained_by_its_symbol_range() {
        let doc = Document::new("file:///workspace/a.ets", 1, "@Component\nstruct A {}");
        let range = TextRange::new(11u32.into(), 21u32.into());
        let selection = TextRange::empty(10u32.into());
        let tree = render_tree(
            &doc,
            vec![
                OutlineEntry {
                    name: "A".to_string(),
                    detail: "struct",
                    kind: lsp_types::SymbolKind::STRUCT,
                    range,
                    selection_range: TextRange::new(18u32.into(), 19u32.into()),
                    forced_parent: None,
                },
                OutlineEntry {
                    name: "constructor".to_string(),
                    detail: "variable",
                    kind: lsp_types::SymbolKind::VARIABLE,
                    range: selection,
                    selection_range: selection,
                    forced_parent: None,
                },
            ],
        )
        .expect("two outline entries");
        assert_eq!(tree.len(), 2);
        let constructor = tree
            .iter()
            .find(|symbol| symbol.name == "constructor")
            .expect("the synthetic constructor");
        assert_eq!(
            constructor.selection_range,
            lsp_types::Range::new(
                lsp_types::Position::new(0, 10),
                lsp_types::Position::new(0, 10)
            )
        );
    }
}
