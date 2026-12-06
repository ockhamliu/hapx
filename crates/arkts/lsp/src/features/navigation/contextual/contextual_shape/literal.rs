use super::*;

pub(crate) struct SourceObjectMember {
    pub(crate) name: String,
    pub(crate) ty: Option<SurfaceType>,
    pub(crate) checked: bool,
}

/// The TypeScript type of a directly written scalar value.
///
/// ArkUI DSL bodies are not always lowered as ordinary expressions, so this
/// source fact remains available when expression projection has no type.
pub(crate) fn direct_literal_value_type(
    tokens: &[Token],
    text: &str,
    start: usize,
) -> Option<SurfaceType> {
    let token = tokens.get(start)?;
    let name = |name: &str| SurfaceType::Name {
        path: vec![name.to_owned()],
        args: Vec::new(),
    };
    match token.kind {
        TokenKind::Number => Some(name("number")),
        TokenKind::BigInt => Some(name("bigint")),
        TokenKind::String | TokenKind::Template | TokenKind::TemplateHead => Some(name("string")),
        TokenKind::Ident => match token_text(text, token.range) {
            "true" | "false" => Some(name("boolean")),
            _ => None,
        },
        TokenKind::Minus | TokenKind::Plus
            if tokens
                .get(start + 1)
                .is_some_and(|next| next.kind == TokenKind::Number) =>
        {
            Some(name("number"))
        }
        _ => None,
    }
}

/// The structural type of a nested object or array literal written as a
/// property value.
///
/// A nested literal has no declaration of its own, so projection cannot name
/// it. Its members are still read here: scalars and enum/member expressions
/// keep their own types, and nested literals recurse. Overload resolution can
/// then decide whether the written shape accounts for a parameter instead of
/// treating every branch as unknown. A member the reader cannot type keeps the
/// whole literal unknown rather than inventing a shape.
pub(crate) fn nested_literal_value_type(
    semantics: &Semantics<'_, '_>,
    module: &Arc<LoadedModule>,
    tokens: &[Token],
    text: &str,
    open: usize,
    depth: usize,
) -> Option<SurfaceType> {
    if depth >= GROUP_DEPTH {
        return None;
    }
    match tokens.get(open)?.kind {
        TokenKind::LBrace => {
            object_literal_value_type(semantics, module, tokens, text, open, depth)
        }
        TokenKind::LBracket => {
            array_literal_value_type(semantics, module, tokens, text, open, depth)
        }
        _ => None,
    }
}

fn object_literal_value_type(
    semantics: &Semantics<'_, '_>,
    module: &Arc<LoadedModule>,
    tokens: &[Token],
    text: &str,
    open: usize,
    depth: usize,
) -> Option<SurfaceType> {
    let members = object_literal_members(tokens, text, open)?;
    let mut shapes = Vec::with_capacity(members.len());
    for member in members {
        let range = member.value?;
        let start = tokens
            .iter()
            .position(|token| token.range.start() == range.start())?;
        let end = tokens
            .iter()
            .rposition(|token| token.range.end() == range.end())?;
        let ty = nested_member_value_type(semantics, module, tokens, text, start, end, depth)?;
        shapes.push(SurfaceMemberShape {
            name: member.name,
            ty,
            optional: false,
            method: false,
        });
    }
    Some(SurfaceType::Object(shapes))
}

fn array_literal_value_type(
    semantics: &Semantics<'_, '_>,
    module: &Arc<LoadedModule>,
    tokens: &[Token],
    text: &str,
    open: usize,
    depth: usize,
) -> Option<SurfaceType> {
    let close = matching_group_end(tokens, open)?;
    if close == open + 1 {
        return None;
    }
    let mut elements = Vec::new();
    let mut start = open + 1;
    let mut nested = 0usize;
    for index in open + 1..close {
        match tokens[index].kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => nested += 1,
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                nested = nested.checked_sub(1)?
            }
            TokenKind::Comma if nested == 0 => {
                elements.push(nested_member_value_type(
                    semantics,
                    module,
                    tokens,
                    text,
                    start,
                    index.checked_sub(1)?,
                    depth,
                )?);
                start = index + 1;
            }
            _ => {}
        }
    }
    elements.push(nested_member_value_type(
        semantics,
        module,
        tokens,
        text,
        start,
        close.checked_sub(1)?,
        depth,
    )?);
    let mut elements = elements.into_iter();
    let first = elements.next()?;
    if elements.all(|element| element == first) {
        Some(SurfaceType::Array(Box::new(first)))
    } else {
        None
    }
}

fn nested_member_value_type(
    semantics: &Semantics<'_, '_>,
    module: &Arc<LoadedModule>,
    tokens: &[Token],
    text: &str,
    start: usize,
    end: usize,
    depth: usize,
) -> Option<SurfaceType> {
    if start > end {
        return None;
    }
    direct_literal_value_type(tokens, text, start)
        .or_else(|| nested_literal_value_type(semantics, module, tokens, text, start, depth + 1))
        .or_else(|| {
            semantics
                .surface()
                .project_expression(module, text, tokens, end)
                .map(|expression| expression.ty)
        })
        .filter(|ty| !matches!(ty, SurfaceType::Missing | SurfaceType::Opaque(_)))
}

pub(crate) struct ObjectLiteralMember {
    pub(crate) name: String,
    pub(crate) value: Option<TextRange>,
    pub(crate) value_offset: Option<TextPosition>,
}

/// Read the direct properties of a value object literal. Nested objects,
/// arrays and property values are skipped at the token-group boundary.
pub(crate) fn object_literal_members(
    tokens: &[Token],
    text: &str,
    open: usize,
) -> Option<Vec<ObjectLiteralMember>> {
    let close = matching_group_end(tokens, open)?;
    if tokens.get(open)?.kind != TokenKind::LBrace || close <= open {
        return None;
    }
    let mut members = Vec::new();
    let mut index = open + 1;
    while index < close {
        let token = tokens.get(index)?;
        if token.kind == TokenKind::Comma {
            return None;
        }
        let after = tokens.get(index + 1)?.kind;
        let (name, value_start) = match token.kind {
            TokenKind::Ident
                if matches!(
                    after,
                    TokenKind::Colon | TokenKind::LParen | TokenKind::Comma | TokenKind::RBrace
                ) =>
            {
                (
                    canonical_member_name(token.kind, token_text(text, token.range)),
                    (after == TokenKind::Colon).then_some(index + 2),
                )
            }
            TokenKind::String | TokenKind::Number | TokenKind::BigInt
                if matches!(after, TokenKind::Colon | TokenKind::LParen) =>
            {
                (
                    canonical_member_name(token.kind, token_text(text, token.range)),
                    (after == TokenKind::Colon).then_some(index + 2),
                )
            }
            TokenKind::Ellipsis | TokenKind::LBracket => return None,
            _ => return None,
        };
        let name = name?;

        // Skip the whole property value. A call in a value (`left: compute()`)
        // is not another key; nested groups are skipped by their own proven
        // matching close.
        let scan_start = value_start.unwrap_or(index + 1);
        let (value_end, next) = object_member_end(tokens, scan_start, close)?;
        let value_offset =
            value_start.and_then(|_| tokens.get(value_end).map(|token| token.range.start()));
        let value_begin = value_start
            .and_then(|start| tokens.get(start))
            .map(|token| token.range);
        let value_end = tokens.get(value_end).map(|token| token.range);
        members.push(ObjectLiteralMember {
            name,
            value: value_begin
                .zip(value_end)
                .map(|(start, end)| TextRange::new(start.start(), end.end())),
            value_offset,
        });
        match next {
            Some(next) => index = next,
            None => return Some(members),
        }
    }
    Some(members)
}

/// The token ending one property and, after a comma, the next member's index.
///
/// `start` is the first token after the key (`:` for a value property or `(`
/// for a method). Nested groups are skipped through their matching close, so a
/// comma inside a call or nested object cannot become the next member boundary.
fn object_member_end(
    tokens: &[Token],
    start: usize,
    close: usize,
) -> Option<(usize, Option<usize>)> {
    let mut cursor = start;
    let mut last = start.checked_sub(1)?;
    while cursor <= close {
        match tokens.get(cursor)?.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => {
                last = matching_group_end(tokens, cursor)?;
                cursor = last + 1;
            }
            TokenKind::Comma => return Some((last, Some(cursor + 1))),
            TokenKind::RBrace => return Some((last, None)),
            _ => {
                last = cursor;
                cursor += 1;
            }
        }
    }
    None
}

pub(crate) fn element_types(
    module: &Arc<LoadedModule>,
    ty: &SurfaceType,
    index: usize,
    out: &mut Vec<SurfaceContext>,
) {
    match ty {
        SurfaceType::Array(element) => out.push(SurfaceContext {
            module: module.clone(),
            ty: (**element).clone(),
        }),
        SurfaceType::Tuple(elements) => {
            if let Some(element) = elements.get(index) {
                out.push(SurfaceContext {
                    module: module.clone(),
                    ty: element.clone(),
                });
            }
        }
        SurfaceType::Name { path, args }
            if path.as_slice() == ["Array"] || path.as_slice() == ["ReadonlyArray"] =>
        {
            if let Some(element) = args.first() {
                out.push(SurfaceContext {
                    module: module.clone(),
                    ty: element.clone(),
                });
            }
        }
        SurfaceType::Union(elements) => {
            for element in elements {
                element_types(module, element, index, out);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(source: &str) -> Option<Vec<String>> {
        let tokens = crate::syntax::lex(source).tokens;
        let open = tokens
            .iter()
            .position(|token| token.kind == TokenKind::LBrace)?;
        object_literal_members(&tokens, source, open)
            .map(|members| members.into_iter().map(|member| member.name).collect())
    }

    fn values(source: &str) -> Option<Vec<(String, Option<String>)>> {
        let tokens = crate::syntax::lex(source).tokens;
        let open = tokens
            .iter()
            .position(|token| token.kind == TokenKind::LBrace)?;
        object_literal_members(&tokens, source, open).map(|members| {
            members
                .into_iter()
                .map(|member| {
                    let value = member.value.map(|range| {
                        source[u32::from(range.start()) as usize..u32::from(range.end()) as usize]
                            .to_owned()
                    });
                    (member.name, value)
                })
                .collect()
        })
    }

    #[test]
    fn object_member_names_skip_the_entire_property_value() {
        assert_eq!(
            names("const value = { left: compute(), center: other, nested: { hidden: 1 } };"),
            Some(vec![
                "left".to_owned(),
                "center".to_owned(),
                "nested".to_owned()
            ])
        );
    }

    #[test]
    fn object_member_names_fail_closed_for_spread_and_computed_keys() {
        assert_eq!(names("const value = { ...base, left: 1 };"), None);
        assert_eq!(names("const value = { [name]: 1, left: 1 };"), None);
    }

    #[test]
    fn object_member_names_decode_string_keys() {
        assert_eq!(
            names(r#"const value = { '\u006ceft': 1, "center": 2 };"#),
            Some(vec!["left".to_owned(), "center".to_owned()])
        );
    }

    #[test]
    fn object_members_keep_complete_nested_values_and_quoted_methods() {
        assert_eq!(
            values(
                "const value = { 'left'() { return 1; }, nested: { anchor: 'x' }, call: compute() };"
            ),
            Some(vec![
                ("left".to_owned(), None),
                ("nested".to_owned(), Some("{ anchor: 'x' }".to_owned())),
                ("call".to_owned(), Some("compute()".to_owned())),
            ])
        );
    }
}
