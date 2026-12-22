//! Event stream and sink for constructing an immutable lossless tree.

use text_size::{TextRange, TextSize};

use super::error::SyntaxError;
use super::green::{GreenChild, GreenNode, GreenTreeBuilder};
use super::kind::SyntaxKind;
use super::lexer::{Token, TokenKind};
use super::{Item, ItemKind, Module};
use crate::text::FileText;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// Placeholder used by parser markers until a production completes.
    Tombstone,
    StartNode {
        kind: SyntaxKind,
        /// Distance to a later start event that wraps this completed node.
        forward_parent: Option<u32>,
    },
    Token(SyntaxKind, TextRange),
    FinishNode,
}

/// Produce the initial flat, lossless event stream.
///
/// Grammar productions will progressively replace the flat root with nested
/// events. Trivia is synthesized from gaps between the existing significant
/// lexer tokens, so the legacy parser can remain unchanged during migration.
pub fn lossless_events(
    source: &str,
    tokens: &[Token],
    lexical_errors: &[SyntaxError],
) -> Vec<Event> {
    let mut events = vec![Event::StartNode {
        kind: SyntaxKind::SourceFile,
        forward_parent: None,
    }];
    let mut cursor = 0usize;
    for token in tokens {
        if token.kind == TokenKind::Eof {
            break;
        }
        let start = usize::from(token.range.start());
        emit_trivia(source, cursor, start, lexical_errors, &mut events);
        emit_token(
            SyntaxKind::Token(token.kind),
            token.range,
            lexical_errors,
            &mut events,
        );
        cursor = usize::from(token.range.end());
    }
    emit_trivia(source, cursor, source.len(), lexical_errors, &mut events);
    events.push(Event::FinishNode);
    events
}

/// Produce a lossless event stream with declaration/statement nodes from the
/// compatibility outline. This is the migration bridge: grammar productions
/// can replace individual projected spans without changing the green tree or
/// typed AST APIs.
pub fn structured_events(
    source: &str,
    tokens: &[Token],
    lexical_errors: &[SyntaxError],
    module: &Module,
) -> Vec<Event> {
    let flat = lossless_events(source, tokens, lexical_errors);
    let pieces = pieces_from_events(&flat);
    let root = NodeSpan {
        kind: SyntaxKind::SourceFile,
        range: text_range(0, source.len()),
        children: module.items.iter().map(NodeSpan::from_item).collect(),
    };
    let mut events = Vec::new();
    let mut piece_index = 0usize;
    emit_span(&root, &pieces, &mut piece_index, &mut events);
    events
}

/// Build a tree whose tokens read `source`.
///
/// The convenience form for callers that hold a `&str`: it creates one text
/// generation over `source`. A parse that already has an immutable generation
/// uses [`sink_file`] so the tree shares it.
pub fn sink(source: &str, events: &[Event]) -> GreenNode {
    sink_file(&FileText::from(source), events)
}

/// Build a tree whose tokens are ranges in `text`.
///
/// The arena's three arrays are reserved from the event stream itself: every
/// `Token` event becomes one token record, every `StartNode` one node record
/// (a forward-parent chain is a list of `StartNode`s, one node each), and every
/// one of those becomes one child edge. Reserving exactly means the builder
/// never grows a `Vec`, so one parse pays a fixed handful of allocations
/// instead of one child array per node.
pub(crate) fn sink_file(text: &FileText, events: &[Event]) -> GreenNode {
    #[derive(Debug)]
    struct Frame {
        kind: SyntaxKind,
        children: Vec<GreenChild>,
    }

    let mut node_count = 0usize;
    let mut token_count = 0usize;
    for event in events {
        match event {
            Event::Token(..) => token_count += 1,
            Event::StartNode { .. } => node_count += 1,
            Event::Tombstone | Event::FinishNode => {}
        }
    }
    let mut builder =
        GreenTreeBuilder::with_capacity(node_count, token_count, node_count + token_count);

    let mut events = events.to_vec();
    let mut stack = Vec::<Frame>::new();
    let mut root = None;
    for index in 0..events.len() {
        let event = std::mem::replace(&mut events[index], Event::Tombstone);
        match event {
            Event::Tombstone => {}
            Event::StartNode {
                kind,
                forward_parent,
            } => {
                let mut kinds = vec![kind];
                let mut current_index = index;
                let mut next = forward_parent;
                while let Some(distance) = next {
                    current_index += distance as usize;
                    let forwarded = std::mem::replace(
                        events.get_mut(current_index).unwrap_or_else(|| {
                            panic!("forward-parent event points outside the event stream")
                        }),
                        Event::Tombstone,
                    );
                    let Event::StartNode {
                        kind,
                        forward_parent,
                    } = forwarded
                    else {
                        panic!("forward-parent event does not point to a start node");
                    };
                    kinds.push(kind);
                    next = forward_parent;
                }
                for kind in kinds.into_iter().rev() {
                    stack.push(Frame {
                        kind,
                        children: Vec::new(),
                    });
                }
            }
            Event::Token(kind, range) => {
                if let Some(frame) = stack.last_mut() {
                    frame.children.push(builder.token(kind, range, text));
                }
            }
            Event::FinishNode => {
                let Some(frame) = stack.pop() else {
                    continue;
                };
                let node = builder.node(frame.kind, frame.children);
                match stack.last_mut() {
                    Some(parent) => parent.children.push(node),
                    None => root = Some(node),
                }
            }
        }
    }
    let root = match root {
        Some(root) => root,
        None => builder.node(SyntaxKind::SourceFile, Vec::new()),
    };
    builder.finish(root)
}

pub(crate) fn emit_trivia(
    source: &str,
    mut start: usize,
    end: usize,
    errors: &[SyntaxError],
    events: &mut Vec<Event>,
) {
    let bytes = source.as_bytes();
    while start < end {
        let (kind, piece_end) = if start == 0 && bytes.get(..2) == Some(b"#!") {
            let tail = source[start..end]
                .find('\n')
                .map_or(end, |relative| start + relative);
            (SyntaxKind::Shebang, tail)
        } else if bytes.get(start..start + 2) == Some(b"//") {
            let tail = source[start..end]
                .find('\n')
                .map_or(end, |relative| start + relative);
            (SyntaxKind::LineComment, tail)
        } else if bytes.get(start..start + 2) == Some(b"/*") {
            let tail = source[start + 2..end]
                .find("*/")
                .map_or(end, |relative| start + 2 + relative + 2);
            (SyntaxKind::BlockComment, tail)
        } else {
            let mut tail = start;
            while tail < end
                && !source[tail..].starts_with("//")
                && !source[tail..].starts_with("/*")
            {
                tail += source[tail..].chars().next().map_or(1, char::len_utf8);
            }
            (SyntaxKind::Whitespace, tail)
        };
        let piece_end = piece_end.max(start + 1).min(end);
        emit_token(kind, text_range(start, piece_end), errors, events);
        start = piece_end;
    }
}

pub(crate) fn emit_token(
    kind: SyntaxKind,
    range: TextRange,
    errors: &[SyntaxError],
    events: &mut Vec<Event>,
) {
    let erroneous = errors
        .iter()
        .any(|error| ranges_intersect(error.range, range));
    if erroneous {
        events.push(Event::StartNode {
            kind: SyntaxKind::Error,
            forward_parent: None,
        });
    }
    events.push(Event::Token(kind, range));
    if erroneous {
        events.push(Event::FinishNode);
    }
}

#[derive(Debug, Clone)]
struct NodeSpan {
    kind: SyntaxKind,
    range: TextRange,
    children: Vec<NodeSpan>,
}

impl NodeSpan {
    fn from_item(item: &Item) -> NodeSpan {
        NodeSpan {
            kind: syntax_kind(item.kind),
            range: item.range,
            children: projection_children(item),
        }
    }
}

/// The projected child nodes of an item in the migration bridge.
///
/// Variable/field items carry their declarator list as member items
/// (gap plan §7 item 3, binder modeling). The real CST models those
/// declarators as `VariableDeclarator` nodes — not declaration kinds —
/// inside the declaration node itself, so the projection must not re-emit
/// them as declaration nodes or the migration-oracle tree comparison would
/// diverge from the grammar-native tree. Control-flow bodies (if/while/
/// for/switch/try members) are projected normally: their blocks and nested
/// declarations exist as nodes in both trees.
fn projection_children(item: &Item) -> Vec<NodeSpan> {
    if matches!(
        item.kind,
        ItemKind::Const | ItemKind::Let | ItemKind::Var | ItemKind::Field
    ) {
        Vec::new()
    } else {
        item.members.iter().map(NodeSpan::from_item).collect()
    }
}

#[derive(Debug, Clone, Copy)]
struct Piece {
    kind: SyntaxKind,
    range: TextRange,
    erroneous: bool,
}

fn pieces_from_events(events: &[Event]) -> Vec<Piece> {
    let mut erroneous_depth = 0usize;
    let mut pieces = Vec::new();
    for event in events {
        match *event {
            Event::Tombstone => {}
            Event::StartNode {
                kind: SyntaxKind::Error,
                ..
            } => erroneous_depth += 1,
            Event::StartNode { .. } => {}
            Event::Token(kind, range) => pieces.push(Piece {
                kind,
                range,
                erroneous: erroneous_depth > 0,
            }),
            Event::FinishNode if erroneous_depth > 0 => erroneous_depth -= 1,
            Event::FinishNode => {}
        }
    }
    pieces
}

fn emit_span(span: &NodeSpan, pieces: &[Piece], index: &mut usize, events: &mut Vec<Event>) {
    events.push(Event::StartNode {
        kind: span.kind,
        forward_parent: None,
    });
    for child in &span.children {
        emit_pieces_until(child.range.start(), pieces, index, events);
        emit_span(child, pieces, index, events);
    }
    emit_pieces_until(span.range.end(), pieces, index, events);
    events.push(Event::FinishNode);
}

fn emit_pieces_until(
    boundary: TextSize,
    pieces: &[Piece],
    index: &mut usize,
    events: &mut Vec<Event>,
) {
    while let Some(piece) = pieces.get(*index) {
        if piece.range.end() > boundary {
            break;
        }
        if piece.erroneous {
            events.push(Event::StartNode {
                kind: SyntaxKind::Error,
                forward_parent: None,
            });
        }
        events.push(Event::Token(piece.kind, piece.range));
        if piece.erroneous {
            events.push(Event::FinishNode);
        }
        *index += 1;
    }
}

pub(crate) const fn syntax_kind(kind: ItemKind) -> SyntaxKind {
    match kind {
        ItemKind::Import => SyntaxKind::ImportDeclaration,
        ItemKind::Package => SyntaxKind::PackageDeclaration,
        ItemKind::Export => SyntaxKind::ExportDeclaration,
        ItemKind::ExportAssignment => SyntaxKind::ExportAssignment,
        ItemKind::Function => SyntaxKind::FunctionDeclaration,
        ItemKind::Const | ItemKind::Let | ItemKind::Var => SyntaxKind::VariableDeclaration,
        ItemKind::Class => SyntaxKind::ClassDeclaration,
        ItemKind::ClassExpression => SyntaxKind::ClassExpression,
        ItemKind::ObjectLiteral => SyntaxKind::ObjectExpression,
        ItemKind::Struct => SyntaxKind::StructDeclaration,
        ItemKind::Interface => SyntaxKind::InterfaceDeclaration,
        ItemKind::Annotation => SyntaxKind::AnnotationDeclaration,
        ItemKind::Enum => SyntaxKind::EnumDeclaration,
        ItemKind::EnumMember => SyntaxKind::EnumMember,
        ItemKind::Field => SyntaxKind::FieldDeclaration,
        ItemKind::TypeAlias => SyntaxKind::TypeAliasDeclaration,
        ItemKind::Namespace => SyntaxKind::NamespaceDeclaration,
        ItemKind::ArrowFunction => SyntaxKind::ArrowFunctionExpression,
        ItemKind::Call => SyntaxKind::CallExpression,
        ItemKind::Block => SyntaxKind::BlockStatement,
        ItemKind::Statement | ItemKind::Expression => SyntaxKind::ExpressionStatement,
    }
}

fn ranges_intersect(left: TextRange, right: TextRange) -> bool {
    left.start() < right.end() && right.start() < left.end()
}

fn text_range(start: usize, end: usize) -> TextRange {
    TextRange::new(text_size(start), text_size(end))
}

/// One byte offset of the source, as a [`TextSize`].
///
/// Same treatment as the lexer's and the green tree's size helpers, for the
/// same reason: the `min` saturates rather than wraps, and it never fires for
/// text this crate builds a tree over — a source is read through the loader
/// seam or held as an editor overlay, and both are bounded by
/// the caller's input cap (the language server's `MAX_INPUT_FILE_BYTES`,
/// 64 MiB).
fn text_size(offset: usize) -> TextSize {
    TextSize::new(offset.min(u32::MAX as usize) as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::green::GreenElement;
    use crate::lexer::lex;

    #[test]
    fn event_sink_preserves_mixed_trivia_and_tokens() {
        let source = "#!/usr/bin/env arkts\n// lead\nconst /* name */ value = 1;\n";
        let lexed = lex(source);
        let events = lossless_events(source, &lexed.tokens, &lexed.errors);
        let green = sink(source, &events);
        assert_eq!(green.text(), source);
        assert_eq!(green.text_len(), text_size(source.len()));
        let kinds: Vec<_> = green.tokens().iter().map(|token| token.kind()).collect();
        assert!(kinds.contains(&SyntaxKind::Shebang));
        assert!(kinds.contains(&SyntaxKind::LineComment));
        assert!(kinds.contains(&SyntaxKind::BlockComment));
        assert!(kinds.contains(&SyntaxKind::Whitespace));
    }

    #[test]
    fn lexical_failure_is_wrapped_in_error_node_without_losing_text() {
        let source = "const value = §;";
        let lexed = lex(source);
        let events = lossless_events(source, &lexed.tokens, &lexed.errors);
        let green = sink(source, &events);
        assert_eq!(green.text(), source);
        assert!(green.contains_node(SyntaxKind::Error));
    }

    #[test]
    fn sink_resolves_forward_parent_chains_for_pratt_nodes() {
        let source = "a+b";
        let events = [
            Event::StartNode {
                kind: SyntaxKind::SourceFile,
                forward_parent: None,
            },
            Event::StartNode {
                kind: SyntaxKind::IdentifierExpression,
                forward_parent: Some(3),
            },
            Event::Token(SyntaxKind::Token(TokenKind::Ident), text_range(0, 1)),
            Event::FinishNode,
            Event::StartNode {
                kind: SyntaxKind::BinaryExpression,
                forward_parent: None,
            },
            Event::Token(SyntaxKind::Token(TokenKind::Plus), text_range(1, 2)),
            Event::StartNode {
                kind: SyntaxKind::IdentifierExpression,
                forward_parent: None,
            },
            Event::Token(SyntaxKind::Token(TokenKind::Ident), text_range(2, 3)),
            Event::FinishNode,
            Event::FinishNode,
            Event::FinishNode,
        ];
        let green = sink(source, &events);
        assert_eq!(green.text(), source);
        let GreenElement::Node(binary) = green.children().at(0) else {
            panic!("expected binary expression");
        };
        assert_eq!(binary.kind(), SyntaxKind::BinaryExpression);
        assert_eq!(binary.text(), source);
        let GreenElement::Node(left) = binary.children().at(0) else {
            panic!("expected left identifier expression");
        };
        assert_eq!(left.kind(), SyntaxKind::IdentifierExpression);
        assert_eq!(left.text(), "a");
    }
}
