//! Pure rendering of declarations and signatures. No snapshot, no module
//! graph, no provider read.

use std::collections::HashSet;

use crate::syntax::ast::{Item, ItemKind};
use crate::syntax::{Token, TokenKind};
use crate::text::TextRange;

use super::model::*;
use super::type_parser::*;

/// The declared parameters between a call's parentheses: exact source slices,
/// with optional/rest/default markers and the declared type read back.
pub(super) fn parse_parameters(
    text: &ModuleText,
    tokens: &[Token],
    unbound: &HashSet<String>,
) -> Vec<SurfaceParameter> {
    let mut parameters = Vec::new();
    let mut start = 0usize;
    let mut depth = 0i32;
    for (index, token) in tokens.iter().enumerate() {
        match token.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace | TokenKind::Lt => {
                depth += 1
            }
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace | TokenKind::Gt => {
                depth -= 1
            }
            TokenKind::Comma if depth == 0 => {
                push_parameter(text, &tokens[start..index], unbound, &mut parameters);
                start = index + 1;
            }
            _ => {}
        }
    }
    push_parameter(text, &tokens[start..], unbound, &mut parameters);
    parameters
}

pub(super) fn push_parameter(
    text: &ModuleText,
    tokens: &[Token],
    unbound: &HashSet<String>,
    out: &mut Vec<SurfaceParameter>,
) {
    let (Some(first), Some(last)) = (tokens.first(), tokens.last()) else {
        return;
    };
    let start = u32::from(first.range.start()) as usize;
    let end = u32::from(last.range.end()) as usize;
    let Some(slice) = text.text().get(start..end) else {
        return;
    };
    let label = collapse(slice);
    if label.is_empty() {
        return;
    }
    let rest = first.kind == TokenKind::Ellipsis || label.starts_with("...");
    let optional = tokens.iter().any(|token| token.kind == TokenKind::Question);
    let default = tokens
        .iter()
        .rposition(|token| token.kind == TokenKind::Eq)
        .and_then(|index| {
            let after = tokens.get(index + 1)?;
            let start = u32::from(after.range.start()) as usize;
            let end = u32::from(tokens.last()?.range.end()) as usize;
            let slice = text.text().get(start..end)?;
            let collapsed = collapse(slice);
            (!collapsed.is_empty()).then_some(collapsed)
        });
    out.push(SurfaceParameter {
        label,
        optional: optional || default.is_some(),
        rest,
        default,
        ty: read_surface_type(
            parameter_annotation(text, tokens).as_deref().unwrap_or(""),
            unbound,
        ),
    });
}

/// The declared type of one parameter's token slice: everything after a
/// top-level `:`, before a top-level `=` default, collapsed.
pub(super) fn parameter_annotation(text: &ModuleText, tokens: &[Token]) -> Option<String> {
    let mut depth = 0i32;
    let mut colon = None;
    let mut stop = tokens.len();
    for (index, token) in tokens.iter().enumerate() {
        match token.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace | TokenKind::Lt => {
                depth += 1
            }
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace | TokenKind::Gt => {
                depth -= 1
            }
            TokenKind::Colon if depth == 0 => colon = colon.or(Some(index)),
            TokenKind::Eq if depth == 0 && colon.is_some() => {
                stop = index;
                break;
            }
            _ => {}
        }
    }
    let value = tokens.get(colon? + 1..stop)?;
    let (Some(first), Some(last)) = (value.first(), value.last()) else {
        return None;
    };
    let start = u32::from(first.range.start()) as usize;
    let end = u32::from(last.range.end()) as usize;
    let slice = text.text().get(start..end)?;
    let collapsed = collapse(slice);
    (!collapsed.is_empty()).then_some(collapsed)
}

/// The declared return type after a call's closing parenthesis.
pub(super) fn parse_return_type(text: &ModuleText, tokens: &[Token]) -> Option<String> {
    let colon = tokens.first()?;
    if colon.kind != TokenKind::Colon {
        return None;
    }
    let mut depth = 0i32;
    let mut first = None;
    let mut last = None;
    for token in &tokens[1..] {
        match token.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace | TokenKind::Lt => {
                depth += 1
            }
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace | TokenKind::Gt => {
                depth -= 1
            }
            TokenKind::Semi if depth == 0 => break,
            _ => {}
        }
        if first.is_none() {
            first = Some(token.range.start());
        }
        last = Some(token.range.end());
    }
    let (start, end) = (first?, last?);
    let slice = text
        .text()
        .get(u32::from(start) as usize..u32::from(end) as usize)?;
    let collapsed = collapse(slice);
    (!collapsed.is_empty()).then_some(collapsed)
}

/// The index of the token closing the bracket opened at `open`, or `None` for
/// an unterminated group (recovery).
pub(super) fn matching_close(
    tokens: &[Token],
    open: usize,
    open_kind: TokenKind,
    close_kind: TokenKind,
) -> Option<usize> {
    let mut depth = 0usize;
    for (index, token) in tokens.iter().enumerate().skip(open) {
        if token.kind == open_kind {
            depth += 1;
        } else if token.kind == close_kind {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return Some(index);
            }
        }
    }
    None
}

/// The rendered declaration line: kind + name (+ heritage, signature or
/// annotation).
pub(super) fn render_headline(text: &ModuleText, item: &Item) -> String {
    let name = item.name.as_deref().unwrap_or("<anonymous>");
    match item.kind {
        ItemKind::Function => {
            let signature = {
                let tokens = text.tokens_in(header_range(item));
                render_callable_headline(text, tokens, item)
            };
            format!("function {signature}")
        }
        ItemKind::Class => format!("class {name}{}", heritage_text(text, item)),
        ItemKind::Struct => format!("struct {name}{}", heritage_text(text, item)),
        ItemKind::Interface => format!("interface {name}{}", heritage_text(text, item)),
        ItemKind::Namespace => format!("namespace {name}"),
        ItemKind::Enum => format!("enum {name}"),
        ItemKind::Const | ItemKind::Let | ItemKind::Var => {
            let keyword = match item.kind {
                ItemKind::Const => "const",
                ItemKind::Let => "let",
                _ => "var",
            };
            match annotation_slice(text, item) {
                Some(annotation) => format!("{keyword} {name}: {annotation}"),
                None => format!("{keyword} {name}"),
            }
        }
        ItemKind::Field => match annotation_slice(text, item) {
            Some(annotation) => format!("{name}: {annotation}"),
            None => name.to_string(),
        },
        ItemKind::TypeAlias => format!("type {name}"),
        _ => name.to_string(),
    }
}

/// The owner-qualified headline of a class/struct/interface member.
///
/// This path is deliberately syntax-only so a same-file member hover does not
/// build the module graph. It covers declarations whose written signature or
/// annotation gives the complete answer; an inferred return or initializer
/// stays on the historical binder headline.
pub(crate) fn render_type_member_headline(
    source: &str,
    owner: &Item,
    member: &Item,
) -> Option<String> {
    if !matches!(
        owner.kind,
        ItemKind::Class | ItemKind::Struct | ItemKind::Interface | ItemKind::Enum
    ) {
        return None;
    }
    let owner_name = owner.name.as_deref()?;
    let name = member.name.as_deref()?;
    if owner.kind == ItemKind::Enum {
        if member.kind != ItemKind::EnumMember {
            return None;
        }
        let member_text =
            source.get(usize::from(member.range.start())..usize::from(member.range.end()))?;
        let initializer = member_text
            .split_once('=')
            .map(|(_, value)| collapse(value))
            .filter(|value| !value.is_empty())
            .map(|value| format!(" = {value}"))
            .unwrap_or_default();
        return Some(format!("(enum member) {owner_name}.{name}{initializer}"));
    }
    if member
        .signature
        .as_ref()
        .is_some_and(|signature| signature.accessor.is_some())
    {
        return None;
    }
    let owner_generics = type_parameter_suffix(source, owner)?;
    let header = source
        .get(usize::from(header_range(member).start())..usize::from(header_range(member).end()))?;
    match member.kind {
        ItemKind::Function => {
            let header_tokens = type_tokens(header);
            let optional = if member_optional_syntax(&header_tokens, member)? {
                "?"
            } else {
                ""
            };
            let parameters_range = member.signature.as_ref()?.parameters_range;
            let parameters = source
                .get(usize::from(parameters_range.start())..usize::from(parameters_range.end()))?;
            let returns_source = source.get(
                usize::from(parameters_range.end())..usize::from(header_range(member).end()),
            )?;
            let return_tokens = type_tokens(returns_source);
            let returns = callable_return_text(returns_source, &return_tokens)?;
            Some(format!(
                "(method) {owner_name}{owner_generics}.{name}{optional}{}{}: {returns}",
                type_parameter_suffix(source, member)?,
                collapse(parameters),
            ))
        }
        ItemKind::Field | ItemKind::Const | ItemKind::Let | ItemKind::Var => {
            let tokens = type_tokens(header);
            let annotation = value_annotation(header, &tokens, member)?;
            if member_optional_syntax(&tokens, member)? {
                let read_type = if annotation.split('|').any(|part| part.trim() == "undefined") {
                    annotation
                } else {
                    format!("{annotation} | undefined")
                };
                Some(format!(
                    "(property) {owner_name}{owner_generics}.{name}?: {read_type}"
                ))
            } else {
                Some(format!(
                    "(property) {owner_name}{owner_generics}.{name}: {annotation}"
                ))
            }
        }
        _ => None,
    }
}

/// The direct type member whose name token is `name_range`.
///
/// Recursion stops at the first container that owns the declaration, so a
/// parameter or local in a method body can never be mistaken for a member.
pub(crate) fn enclosing_type_member(
    items: &[Item],
    name_range: TextRange,
) -> Option<(&Item, &Item)> {
    for item in items {
        if name_range.start() < item.range.start() || item.range.end() < name_range.end() {
            continue;
        }
        if let Some(member) = item
            .members
            .iter()
            .find(|member| member.name_range == Some(name_range))
        {
            return matches!(
                item.kind,
                ItemKind::Class | ItemKind::Struct | ItemKind::Interface | ItemKind::Enum
            )
            .then_some((item, member));
        }
        if let Some(found) = enclosing_type_member(&item.members, name_range) {
            return Some(found);
        }
    }
    None
}

fn type_parameter_suffix(source: &str, item: &Item) -> Option<String> {
    let header = source
        .get(usize::from(header_range(item).start())..usize::from(header_range(item).end()))?;
    let tokens = type_tokens(header);
    let name_start = item.name_range?.start();
    let name_index = tokens
        .iter()
        .position(|token| token.range.start() + header_range(item).start() == name_start)?;
    let mut cursor = name_index + 1;
    if tokens
        .get(cursor)
        .is_some_and(|token| matches!(token.kind, TokenKind::Question | TokenKind::Exclamation))
    {
        cursor += 1;
    }
    let Some(next) = tokens.get(cursor) else {
        return Some(String::new());
    };
    if next.kind != TokenKind::Lt {
        return Some(String::new());
    }

    let mut names = Vec::new();
    let mut angle_depth = 0usize;
    let mut group_depth = 0usize;
    let mut expect_name = true;
    for token in &tokens[cursor..] {
        match token.kind {
            TokenKind::Lt => {
                angle_depth += 1;
            }
            TokenKind::Gt => {
                if angle_depth == 1 && expect_name {
                    return None;
                }
                angle_depth = angle_depth.checked_sub(1)?;
                if angle_depth == 0 {
                    return (group_depth == 0 && !names.is_empty())
                        .then(|| format!("<{}>", names.join(", ")));
                }
            }
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => group_depth += 1,
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                group_depth = group_depth.checked_sub(1)?
            }
            TokenKind::Comma if angle_depth == 1 && group_depth == 0 => {
                if expect_name {
                    return None;
                }
                expect_name = true;
            }
            TokenKind::Ident if angle_depth == 1 && group_depth == 0 && expect_name => {
                let start = usize::from(token.range.start());
                let end = usize::from(token.range.end());
                let name = header.get(start..end)?;
                if matches!(name, "const" | "in" | "out") {
                    continue;
                }
                names.push(name.to_string());
                expect_name = false;
            }
            _ => {}
        }
    }
    None
}

fn callable_return_text(source: &str, tokens: &[Token]) -> Option<String> {
    let colon = tokens.first()?;
    if colon.kind != TokenKind::Colon {
        return None;
    }
    let mut depth = 0i32;
    let mut first = None;
    let mut last = None;
    for token in &tokens[1..] {
        match token.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace | TokenKind::Lt => {
                depth += 1
            }
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace | TokenKind::Gt => {
                depth -= 1
            }
            TokenKind::Semi if depth == 0 => break,
            _ => {}
        }
        first.get_or_insert(token.range.start());
        last = Some(token.range.end());
    }
    source
        .get(usize::from(first?)..usize::from(last?))
        .map(collapse)
        .filter(|text| !text.is_empty())
}

fn value_annotation(source: &str, tokens: &[Token], item: &Item) -> Option<String> {
    let name_start = u32::from(item.name_range?.start());
    let header_start = header_range(item).start();
    let index = tokens
        .iter()
        .position(|token| u32::from(token.range.start() + header_start) == name_start)?;
    let mut cursor = index + 1;
    if tokens
        .get(cursor)
        .is_some_and(|token| matches!(token.kind, TokenKind::Question | TokenKind::Exclamation))
    {
        cursor += 1;
    }
    if tokens.get(cursor)?.kind != TokenKind::Colon {
        return None;
    }
    cursor += 1;
    let mut depth = 0i32;
    let mut first = None;
    let mut last = None;
    for token in &tokens[cursor..] {
        match token.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace | TokenKind::Lt => {
                depth += 1
            }
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace | TokenKind::Gt => {
                depth -= 1
            }
            TokenKind::Eq | TokenKind::Semi | TokenKind::Comma if depth == 0 => break,
            _ => {}
        }
        first.get_or_insert(token.range.start());
        last = Some(token.range.end());
    }
    source
        .get(usize::from(first?)..usize::from(last?))
        .map(collapse)
        .filter(|text| !text.is_empty())
}

fn member_optional_syntax(tokens: &[Token], item: &Item) -> Option<bool> {
    let name_start = u32::from(item.name_range?.start());
    let header_start = header_range(item).start();
    let index = tokens
        .iter()
        .position(|token| u32::from(token.range.start() + header_start) == name_start)?;
    Some(
        tokens
            .get(index + 1)
            .is_some_and(|token| token.kind == TokenKind::Question),
    )
}

/// [`render_callable`](SdkSurface::render_callable)'s label, for the headline
/// path where no full surface is needed.
pub(super) fn render_callable_headline(text: &ModuleText, tokens: &[Token], item: &Item) -> String {
    let Some(open) = tokens
        .iter()
        .position(|token| token.kind == TokenKind::LParen)
    else {
        return item.name.clone().unwrap_or_default();
    };
    let Some(close) = matching_close(tokens, open, TokenKind::LParen, TokenKind::RParen) else {
        return item.name.clone().unwrap_or_default();
    };
    let Some(start) = tokens.get(open) else {
        return item.name.clone().unwrap_or_default();
    };
    let end = tokens
        .get(close)
        .map_or(start.range.end(), |token| token.range.end());
    let params = text
        .text()
        .get(u32::from(start.range.start()) as usize..u32::from(end) as usize)
        .map_or_else(String::new, collapse);
    let returns = parse_return_type(text, &tokens[close + 1..])
        .map_or_else(String::new, |returns| format!(": {returns}"));
    format!(
        "{}{generics}{params}{returns}",
        item.name.clone().unwrap_or_default(),
        generics = {
            let parameters = type_parameters_of(text, item);
            if parameters.is_empty() {
                String::new()
            } else {
                format!("<{}>", parameters.join(", "))
            }
        }
    )
}

/// The raw heritage text after a class/interface name (`extends …`).
pub(super) fn heritage_text(text: &ModuleText, item: &Item) -> String {
    let Some(name_range) = item.name_range else {
        return String::new();
    };
    let start = u32::from(name_range.end()) as usize;
    let end = u32::from(header_range(item).end()) as usize;
    text.text()
        .get(start..end)
        .map_or_else(String::new, |slice| {
            let collapsed = collapse(slice);
            if collapsed.is_empty() {
                String::new()
            } else {
                format!(" {collapsed}")
            }
        })
}
