use super::*;

impl<'a> Navigation<'a> {
    pub(super) fn array_element_context(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        open: usize,
        close: usize,
        walk: &mut AliasWalk,
        depth: usize,
    ) -> ObjectLiteralContext {
        let text = file.document.text();
        let Some((array_open, array_close)) = enclosing_group(tokens, open)
            .filter(|parent| tokens[*parent].kind == TokenKind::LBracket)
            .and_then(|parent| Some((parent, matching_group_end(tokens, parent)?)))
            .filter(|(parent, end)| {
                close < *end
                    && (open == parent + 1 || tokens[open - 1].kind == TokenKind::Comma)
                    && (close + 1 == *end || tokens[close + 1].kind == TokenKind::Comma)
            })
        else {
            return ObjectLiteralContext::Inferred;
        };
        let Some((eq, outer)) = initializer_eq_before(tokens, array_open, array_close) else {
            return self.array_property_element_context(
                file,
                tokens,
                array_open,
                array_close,
                walk,
                depth,
            );
        };
        let Some(start) = declarator_annotation_start(tokens, text, eq) else {
            return ObjectLiteralContext::Inferred;
        };
        match literal_value_boundary(tokens, text, outer) {
            LiteralValueBoundary::Value => {
                self.written_array_element(file, tokens, start, eq, walk)
            }
            LiteralValueBoundary::Unknown => ObjectLiteralContext::Ambiguous,
            LiteralValueBoundary::Subexpression => ObjectLiteralContext::Inferred,
        }
    }

    fn array_property_element_context(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        array_open: usize,
        array_close: usize,
        walk: &mut AliasWalk,
        depth: usize,
    ) -> ObjectLiteralContext {
        let text = file.document.text();
        let Some(key_index) = array_open.checked_sub(2) else {
            return ObjectLiteralContext::Inferred;
        };
        let key = &tokens[key_index];
        if tokens[key_index + 1].kind != TokenKind::Colon {
            return ObjectLiteralContext::Inferred;
        }
        let Some(parent_open) = enclosing_group(tokens, key_index) else {
            return ObjectLiteralContext::Inferred;
        };
        let Some(parent_close) = matching_group_end(tokens, parent_open) else {
            return ObjectLiteralContext::Inferred;
        };
        if !(array_close + 1 == parent_close
            || tokens
                .get(array_close + 1)
                .is_some_and(|token| token.kind == TokenKind::Comma))
            || !self.object_literal_group_is_value(
                file,
                tokens,
                parent_open,
                file.namespaces.namespace_at(key.range.start()),
            )
        {
            return ObjectLiteralContext::Inferred;
        }
        let key_text = token_text(text, key.range);
        let name = match key.kind {
            TokenKind::Ident
                if self
                    .object_literal_key(file, tokens, parent_open, parent_close, key_text)
                    .is_some_and(|property| property.key == key.range) =>
            {
                key_text
            }
            TokenKind::String => {
                let Some(name) = key_text.get(1..key_text.len().saturating_sub(1)) else {
                    return ObjectLiteralContext::Inferred;
                };
                if contextual_string_key_range(
                    tokens,
                    text,
                    parent_open,
                    parent_close,
                    key_index,
                    name,
                )
                .is_none()
                {
                    return ObjectLiteralContext::Inferred;
                }
                name
            }
            _ => return ObjectLiteralContext::Inferred,
        };
        let context =
            self.object_literal_context(file, tokens, parent_open, parent_close, walk, depth + 1);
        if matches!(&context, ObjectLiteralContext::Inferred)
            || matches!(&context, ObjectLiteralContext::Bodies(bodies) if bodies.is_empty())
        {
            return ObjectLiteralContext::Inferred;
        }
        let Some((path, identity)) = self.contextual_member(file, name, context) else {
            return ObjectLiteralContext::Ambiguous;
        };
        let module = if path == file.path {
            Some(Arc::clone(file))
        } else {
            self.graph.load(&path)
        };
        let Some(module) = module else {
            return ObjectLiteralContext::Ambiguous;
        };
        let member_tokens = self.tokens(&module);
        let Some(member) = member_at_token(&module, identity.start(), name) else {
            return ObjectLiteralContext::Ambiguous;
        };
        let Some((start, end)) = member_tokens
            .iter()
            .position(|token| token.range == member.name_range)
            .and_then(|index| declaration_type_region(&member_tokens, index))
        else {
            return ObjectLiteralContext::Ambiguous;
        };
        self.written_array_element(&module, &member_tokens, start, end, walk)
    }

    fn written_array_element(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        start: usize,
        end: usize,
        walk: &mut AliasWalk,
    ) -> ObjectLiteralContext {
        let (chain_start, chain_end) = identifier_chain_at(tokens, start);
        let text = file.document.text();
        let suffix_shape = tokens.get(start).map(|token| token.kind) == Some(TokenKind::Ident)
            && chain_start == start
            && chain_end + 3 == end
            && tokens.get(chain_end + 1).map(|token| token.kind) == Some(TokenKind::LBracket)
            && tokens.get(chain_end + 2).map(|token| token.kind) == Some(TokenKind::RBracket);
        let generic_shape = tokens.get(start).map(|token| token.kind) == Some(TokenKind::Ident)
            && chain_start == start
            && chain_end + 4 == end
            && matches!(
                token_text(text, tokens[start].range),
                "Array" | "ReadonlyArray"
            )
            && tokens.get(chain_end + 1).map(|token| token.kind) == Some(TokenKind::Lt)
            && tokens.get(chain_end + 2).map(|token| token.kind) == Some(TokenKind::Ident)
            && tokens.get(chain_end + 3).map(|token| token.kind) == Some(TokenKind::Gt);
        let element_start = match (suffix_shape, generic_shape) {
            (true, false) => start,
            (false, true) => chain_end + 2,
            _ => return ObjectLiteralContext::Ambiguous,
        };
        match self.written_chain_bodies(file, tokens, element_start, walk) {
            Some(bodies) => ObjectLiteralContext::Bodies(bodies),
            None => ObjectLiteralContext::Ambiguous,
        }
    }

    /// The context of an **assignment target** `target = { … }`: the type the
    /// target's own declaration gives it, or [`ObjectLiteralContext::Ambiguous`]
    /// when the target exists but its type cannot be read (a shape that may be
    /// the member's, so the caller refuses rather than guesses).
    pub(super) fn assignment_context(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        eq: usize,
        close: usize,
        walk: &mut AliasWalk,
    ) -> ObjectLiteralContext {
        let text = file.document.text();
        let Some(end) = eq.checked_sub(1) else {
            return ObjectLiteralContext::Inferred;
        };
        if tokens[end].kind != TokenKind::Ident {
            return ObjectLiteralContext::Inferred;
        }
        let field = token_text(text, tokens[end].range);
        let dotted = end.checked_sub(1).map(|at| tokens[at].kind) == Some(TokenKind::Dot);
        if !dotted {
            let Some(AnchorTarget::Local { path, name_range }) =
                self.anchor_target(file, field, tokens[end].range.start())
            else {
                return ObjectLiteralContext::Inferred;
            };
            if path != file.path {
                return ObjectLiteralContext::Inferred;
            }
            // Only a lexical declaration can be assigned to as a value; a
            // document-symbol fallback that names a member is no assignment.
            match binding_at(&file.scope, name_range.start()) {
                Some(binding) if binding.identity == name_range => {}
                _ => return ObjectLiteralContext::Inferred,
            }
            let Some(declaration) = tokens.iter().position(|token| token.range == name_range)
            else {
                return ObjectLiteralContext::Inferred;
            };
            // The literal **is** the declaration's own initializer: it declares
            // the value and takes no type from a reassignment.
            if declaration_initializer(tokens, text, declaration) == Some(close) {
                return ObjectLiteralContext::Inferred;
            }
            return self.declaration_value_context(file, tokens, declaration, walk);
        }
        let Some(receiver) = end.checked_sub(2) else {
            return ObjectLiteralContext::Inferred;
        };
        if tokens[receiver].kind != TokenKind::Ident {
            return ObjectLiteralContext::Inferred;
        }
        if crate::analysis::arkui::is_this_receiver(token_text(text, tokens[receiver].range)) {
            let Some((body_open, side)) = self.this_owning_type_body(file, tokens, receiver) else {
                return ObjectLiteralContext::Ambiguous;
            };
            let Some(declaration) =
                self.member_declaration_at_brace(file, tokens, body_open, field, side)
            else {
                return ObjectLiteralContext::Ambiguous;
            };
            return self.declaration_value_context(file, tokens, declaration, walk);
        }
        let Some((path, identity, _)) = self.value_type_body_identity(file, tokens, receiver, 0)
        else {
            return ObjectLiteralContext::Ambiguous;
        };
        let declaring = match path == file.path {
            true => Arc::clone(file),
            false => match self.graph.load(&path) {
                Some(module) => module,
                None => return ObjectLiteralContext::Ambiguous,
            },
        };
        let declaring_tokens = self.tokens(&declaring);
        let Some(body) = type_bodies(&declaring)
            .into_iter()
            .find(|candidate| candidate.identity == identity)
        else {
            return ObjectLiteralContext::Ambiguous;
        };
        let declaring_text = declaring.document.text();
        let Some(member) = body.children.iter().find(|child| {
            child.name == field
                && member_side_is(&declaring_tokens, declaring_text, child, Side::Instance)
        }) else {
            return ObjectLiteralContext::Ambiguous;
        };
        let Some(declaration) = declaring_tokens
            .iter()
            .position(|token| token.range == member.name_range)
        else {
            return ObjectLiteralContext::Ambiguous;
        };
        self.declaration_value_context(&declaring, &declaring_tokens, declaration, walk)
    }

    /// The context a **declaration** gives a value written to it: its written
    /// annotation, or the type its initializer proves when the declaration has
    /// none (`value = new Count()`). `Ambiguous` for a declaration whose type
    /// cannot be read — the declaration might name the caller's body, so the
    /// answer fails closed rather than dropping a key.
    fn declaration_value_context(
        &self,
        module: &Arc<LoadedModule>,
        tokens: &[Token],
        declaration: usize,
        walk: &mut AliasWalk,
    ) -> ObjectLiteralContext {
        // A method has no value type of its own to assign through.
        if tokens.get(declaration + 1).map(|token| token.kind) == Some(TokenKind::LParen) {
            return ObjectLiteralContext::Inferred;
        }
        if let Some((start, _)) = declaration_type_region(tokens, declaration) {
            return self.written_context(module, tokens, start, walk);
        }
        let text = module.document.text();
        let Some(end) = declaration_initializer(tokens, text, declaration) else {
            return ObjectLiteralContext::Ambiguous;
        };
        match self.value_type_body_identity(module, tokens, end, 0) {
            Some((path, identity, _)) => ObjectLiteralContext::Bodies(vec![(path, identity)]),
            None => ObjectLiteralContext::Ambiguous,
        }
    }
}
