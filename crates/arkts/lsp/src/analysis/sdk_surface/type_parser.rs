//! The type-expression reader and substitution: `TypeReader` plus the
//! structured-type parser. Depends only on `syntax`, `text` and the model.

use std::collections::{HashMap, HashSet};

use crate::syntax::{Token, TokenKind, lex};
use crate::text::TextRange;

use super::model::*;

/// A classified type reference. Only a simple (possibly dotted) named
/// reference is *resolvable*; everything else is displayed verbatim when it is
/// a declaration's own source text, and degrades to `unknown` when it mentions
/// an unbound type parameter.
pub(super) enum TypeRef {
    /// A simple dotted name, optionally with type arguments (which are not
    /// substituted).
    Named { text: String, path: Vec<String> },
    /// A bare type parameter of the enclosing generic declaration.
    Parameter,
    /// Any other type expression (union, array, literal, function, indexed,
    /// mapped, conditional, `import(...)`, …).
    Opaque { text: String, unbound: bool },
    /// No type at all (recovery, an unannotated member).
    Missing,
}

/// A resolved type reference: every declaration in a merged group, an
/// intrinsic type, or nothing.
pub(super) enum ResolvedType {
    Decls(Vec<SurfaceDecl>),
    Intrinsic,
    Unresolved,
}

/// The written type arguments of a named type expression; empty for every other
/// shape.
pub(super) fn written_arguments(written: &SurfaceType) -> &[SurfaceType] {
    match written {
        SurfaceType::Name { args, .. } => args,
        _ => &[],
    }
}

/// The substitution a generic reference introduces: each of `parameters` bound
/// to the written argument at its position, with the enclosing `bindings`
/// applied to that argument first (so `Leaf extends Mid<string>` reaches
/// `Mid<T> extends Base<T>` with `T -> string`). A parameter with no matching
/// argument stays absent: its members keep the honest unbound display rather
/// than a guessed type.
pub(super) fn base_bindings(
    written: &SurfaceType,
    parameters: &[String],
    bindings: &HashMap<String, SurfaceType>,
) -> HashMap<String, SurfaceType> {
    let args = written_arguments(written);
    let mut map = HashMap::new();
    for (index, parameter) in parameters.iter().enumerate() {
        if let Some(argument) = args.get(index) {
            map.insert(parameter.clone(), substitute_type(argument, bindings));
        }
    }
    map
}

/// Substitute every bound type parameter in `ty`, recursively. The empty map is
/// the identity, so a declaration reached without a generic reference keeps its
/// exact declared types.
pub(super) fn substitute_type(
    ty: &SurfaceType,
    bindings: &HashMap<String, SurfaceType>,
) -> SurfaceType {
    if bindings.is_empty() {
        return ty.clone();
    }
    match ty {
        SurfaceType::Parameter(name) => bindings
            .get(name.as_str())
            .cloned()
            .unwrap_or_else(|| ty.clone()),
        SurfaceType::Name { path, args } => {
            if args.is_empty()
                && path.len() == 1
                && let Some(bound) = bindings.get(path[0].as_str())
            {
                return bound.clone();
            }
            SurfaceType::Name {
                path: path.clone(),
                args: args
                    .iter()
                    .map(|argument| substitute_type(argument, bindings))
                    .collect(),
            }
        }
        SurfaceType::Array(element) => {
            SurfaceType::Array(Box::new(substitute_type(element, bindings)))
        }
        SurfaceType::Tuple(elements) => SurfaceType::Tuple(
            elements
                .iter()
                .map(|element| substitute_type(element, bindings))
                .collect(),
        ),
        SurfaceType::Union(members) => SurfaceType::Union(
            members
                .iter()
                .map(|member| substitute_type(member, bindings))
                .collect(),
        ),
        SurfaceType::Intersection(members) => SurfaceType::Intersection(
            members
                .iter()
                .map(|member| substitute_type(member, bindings))
                .collect(),
        ),
        SurfaceType::Function { parameters, ret } => SurfaceType::Function {
            parameters: parameters
                .iter()
                .map(|parameter| substitute_type(parameter, bindings))
                .collect(),
            ret: Box::new(substitute_type(ret, bindings)),
        },
        SurfaceType::Object(members) => SurfaceType::Object(
            members
                .iter()
                .map(|member| SurfaceMemberShape {
                    name: member.name.clone(),
                    ty: substitute_type(&member.ty, bindings),
                    optional: member.optional,
                    method: member.method,
                })
                .collect(),
        ),
        SurfaceType::Literal(_) | SurfaceType::Opaque(_) | SurfaceType::Missing => ty.clone(),
    }
}

/// Render a structured type back to the source-like text the surface displays,
/// as the inverse of [`read_surface_type`] for the modelled shapes. Only a
/// substituted member type is rendered this way; an unsubstituted one keeps the
/// declaration's own spelling.
pub(super) fn render_surface_type(ty: &SurfaceType) -> String {
    match ty {
        SurfaceType::Name { path, args } => {
            let head = path.join(".");
            if args.is_empty() {
                head
            } else {
                format!(
                    "{head}<{}>",
                    args.iter()
                        .map(render_surface_type)
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            }
        }
        SurfaceType::Array(element) => format!("{}[]", render_surface_type(element)),
        SurfaceType::Tuple(elements) => format!(
            "[{}]",
            elements
                .iter()
                .map(render_surface_type)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        SurfaceType::Union(members) => members
            .iter()
            .map(render_surface_type)
            .collect::<Vec<_>>()
            .join(" | "),
        SurfaceType::Intersection(members) => members
            .iter()
            .map(render_surface_type)
            .collect::<Vec<_>>()
            .join(" & "),
        SurfaceType::Function { parameters, ret } => format!(
            "({}) => {}",
            parameters
                .iter()
                .map(render_surface_type)
                .collect::<Vec<_>>()
                .join(", "),
            render_surface_type(ret)
        ),
        SurfaceType::Literal(value) => value.clone(),
        SurfaceType::Object(members) => {
            let body = members
                .iter()
                .map(|member| {
                    let optional = if member.optional { "?" } else { "" };
                    format!(
                        "{}{optional}: {}",
                        member.name,
                        render_surface_type(&member.ty)
                    )
                })
                .collect::<Vec<_>>()
                .join("; ");
            format!("{{ {body} }}")
        }
        SurfaceType::Parameter(name) => name.clone(),
        SurfaceType::Opaque(text) => text.clone(),
        SurfaceType::Missing => "unknown".to_string(),
    }
}

/// Apply a substitution map to one callable signature's parameter and return
/// types. A declaration's own label text is kept verbatim when nothing changed,
/// so an unsubstituted signature renders exactly as written; a substituted
/// parameter's label is rebuilt from its declared prefix (name, `?`, `...`) and
/// the rendered type, keeping its default.
pub(super) fn apply_signature_bindings(
    parameters: Vec<SurfaceParameter>,
    return_type: Option<String>,
    ret: SurfaceType,
    bindings: &HashMap<String, SurfaceType>,
) -> (Vec<SurfaceParameter>, Option<String>, SurfaceType) {
    let parameters: Vec<SurfaceParameter> = parameters
        .into_iter()
        .map(|mut parameter| {
            let substituted = substitute_type(&parameter.ty, bindings);
            if substituted != parameter.ty {
                parameter.label = substituted_parameter_label(&parameter, &substituted);
                parameter.ty = substituted;
            }
            parameter
        })
        .collect();
    let substituted_ret = substitute_type(&ret, bindings);
    let return_type = if substituted_ret == ret {
        return_type
    } else {
        Some(render_surface_type(&substituted_ret))
    };
    (parameters, return_type, substituted_ret)
}

/// One parameter's label with `ty` substituted: the declared prefix before its
/// top-level `:` (modifiers, `...`, the name and `?`) plus the rendered type and
/// the declared default.
pub(super) fn substituted_parameter_label(
    parameter: &SurfaceParameter,
    ty: &SurfaceType,
) -> String {
    let prefix = parameter
        .label
        .split_once(':')
        .map_or(parameter.label.as_str(), |(prefix, _)| prefix.trim_end());
    let mut label = format!("{prefix}: {}", render_surface_type(ty));
    if let Some(default) = &parameter.default {
        label.push_str(" = ");
        label.push_str(default);
    }
    label
}

/// Classify a type expression for resolution. Only a simple (possibly dotted)
/// named reference is *resolvable*; everything else is displayed verbatim when
/// it is a declaration's own source text, and degrades to `unknown` when it
/// mentions an unbound type parameter.
///
/// This is a projection of [`read_surface_type`], the single reader of an
/// annotation, so the two can never disagree about what an annotation says.
pub(super) fn classify_type(type_text: &str, unbound: &HashSet<String>) -> TypeRef {
    let text = collapse(type_text);
    match read_surface_type(&text, unbound) {
        SurfaceType::Missing => TypeRef::Missing,
        SurfaceType::Parameter(_) => TypeRef::Parameter,
        SurfaceType::Name { path, .. } => TypeRef::Named { text, path },
        // A boolean literal type is also an intrinsic type name in this model,
        // so resolution keeps it a named reference.
        SurfaceType::Literal(value) if value == "true" || value == "false" => TypeRef::Named {
            text,
            path: vec![value],
        },
        _ => TypeRef::Opaque {
            text,
            unbound: mentions_unbound(type_text, unbound),
        },
    }
}

/// Whether `type_text` mentions any of `unbound`'s names as an identifier.
///
/// The name is the reader's own word: inside the surface it asks whether an
/// annotation still names an unbound type parameter. It is public because the
/// same reading is the honest test for a *rendered declaration text*: the
/// nominal adapter asks whether a header the surface rendered **before**
/// substitution still spells one of the referenced declaration's type
/// parameters, in which case that text is not a faithful declaration surface
/// for the instantiation.
pub fn mentions_unbound(type_text: &str, unbound: &HashSet<String>) -> bool {
    let text = collapse(type_text);
    type_tokens(&text)
        .iter()
        .any(|token| token.kind == TokenKind::Ident && unbound.contains(token_text(&text, token)))
}

/// Read a type expression into a [`SurfaceType`] tree — the single reading path
/// every annotation goes through. `unbound` is the enclosing declaration's
/// type-parameter set. Anything the reader does not model becomes
/// [`SurfaceType::Opaque`] with its source text, never a fabricated type.
pub(super) fn read_surface_type(type_text: &str, unbound: &HashSet<String>) -> SurfaceType {
    read_surface_type_at(type_text, unbound, 0)
}

/// [`read_surface_type`], `depth` levels deep already: a function type's
/// parameters re-enter the reader, and the cap counts across those re-entries.
pub(super) fn read_surface_type_at(
    type_text: &str,
    unbound: &HashSet<String>,
    depth: usize,
) -> SurfaceType {
    let text = collapse(type_text);
    if text.is_empty() {
        return SurfaceType::Missing;
    }
    let tokens = type_tokens(&text);
    if tokens.is_empty() {
        return SurfaceType::Missing;
    }
    let reader = TypeReader {
        text: &text,
        tokens,
        unbound,
    };
    let (ty, read) = reader.type_at(0, depth);
    if read == reader.tokens.len() {
        ty
    } else {
        SurfaceType::Opaque(text)
    }
}

/// The `(specifier, export)` pair of an exact `import('specifier').export`
/// type spelling — the module-qualified type alias the SDK writes (for example
/// `declare type UIContext = import('../api/@ohos.arkui.UIContext').UIContext`).
///
/// The whole right-hand side must be exactly these six tokens; a call, an
/// argument list, a bare name or any trailing token answers `None`, so callers
/// fail closed instead of reading a module out of a shape the writer did not
/// mean as an alias.
pub(in crate::analysis) fn import_type_alias(rhs: &str) -> Option<(&str, &str)> {
    let tokens = type_tokens(rhs);
    let [import, open, specifier, close, dot, export] = tokens.as_slice() else {
        return None;
    };
    let text = |token: &Token| {
        &rhs[u32::from(token.range.start()) as usize..u32::from(token.range.end()) as usize]
    };
    if text(import) != "import"
        || open.kind != TokenKind::LParen
        || specifier.kind != TokenKind::String
        || close.kind != TokenKind::RParen
        || dot.kind != TokenKind::Dot
        || export.kind != TokenKind::Ident
    {
        return None;
    }
    let literal = text(specifier);
    let quote = literal.chars().next()?;
    let specifier = literal.strip_prefix(quote)?.strip_suffix(quote)?;
    (!specifier.contains('\\')).then_some((specifier, text(export)))
}

/// The `(specifier, export, arguments)` triple of an applied module-qualified
/// type such as `import('../api/@ohos.base').BusinessError<T>`.
pub(in crate::analysis) fn import_type_alias_application(
    rhs: &str,
) -> Option<(&str, &str, Vec<SurfaceType>)> {
    let tokens = type_tokens(rhs);
    if tokens.len() < 6 {
        return None;
    }
    let (head, suffix) = tokens.split_at(6);
    let (specifier, export) =
        import_type_alias(&rhs[..usize::from(suffix.first()?.range.start())])?;
    let [open, .., close] = suffix else {
        return None;
    };
    if open.kind != TokenKind::Lt || close.kind != TokenKind::Gt {
        return None;
    }
    let mut depth = 0usize;
    for token in suffix {
        match token.kind {
            TokenKind::Lt => depth += 1,
            TokenKind::Gt => depth = depth.checked_sub(1)?,
            _ => {}
        }
        if depth == 0 && token.range != close.range {
            return None;
        }
    }
    if depth != 0 || head.len() != 6 {
        return None;
    }
    let application = format!(
        "Import{}",
        &rhs[usize::from(open.range.start())..usize::from(close.range.end())]
    );
    let SurfaceType::Name { args, .. } = read_surface_type(&application, &HashSet::new()) else {
        return None;
    };
    Some((specifier, export, args))
}

/// The significant tokens of a collapsed type expression, with `>>` and `>>>`
/// split so a nested type-argument list closes one `>` at a time.
pub(super) fn type_tokens(text: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    for token in lex(text).tokens {
        let start = u32::from(token.range.start());
        let parts = match token.kind {
            TokenKind::Eof => continue,
            TokenKind::GtGt => 2,
            TokenKind::GtGtGt => 3,
            _ => {
                tokens.push(token);
                continue;
            }
        };
        for level in 0..parts {
            tokens.push(Token {
                kind: TokenKind::Gt,
                range: TextRange::new((start + level).into(), (start + level + 1).into()),
            });
        }
    }
    tokens
}

/// A recursive-descent reader over the crate lexer's tokens, one annotation at
/// a time. Every method returns the node and the position it stopped at, so a
/// caller that cannot account for every token degrades the whole expression
/// instead of guessing at the rest.
pub(super) struct TypeReader<'t> {
    text: &'t str,
    pub(super) tokens: Vec<Token>,
    unbound: &'t HashSet<String>,
}

impl<'t> TypeReader<'t> {
    pub(super) fn kind(&self, pos: usize) -> Option<TokenKind> {
        self.tokens.get(pos).map(|token| token.kind)
    }

    pub(super) fn token_text(&self, pos: usize) -> &'t str {
        self.tokens
            .get(pos)
            .map_or("", |token| token_text(self.text, token))
    }

    /// The collapsed source text of `tokens[start..end]`.
    pub(super) fn slice_text(&self, start: usize, end: usize) -> String {
        if start >= end || end > self.tokens.len() {
            return String::new();
        }
        let begin = u32::from(self.tokens[start].range.start()) as usize;
        let finish = u32::from(self.tokens[end - 1].range.end()) as usize;
        self.text
            .get(begin..finish)
            .map_or_else(String::new, collapse)
    }

    pub(super) fn opaque(&self, start: usize, end: usize) -> SurfaceType {
        SurfaceType::Opaque(self.slice_text(start, end))
    }

    pub(super) fn type_at(&self, pos: usize, depth: usize) -> (SurfaceType, usize) {
        if depth > MAX_TYPE_DEPTH {
            return (self.opaque(pos, self.tokens.len()), self.tokens.len());
        }
        self.union_at(pos, depth)
    }

    pub(super) fn union_at(&self, pos: usize, depth: usize) -> (SurfaceType, usize) {
        let (first, mut cursor) = self.intersection_at(pos, depth);
        let mut parts = vec![first];
        while self.kind(cursor) == Some(TokenKind::Pipe) {
            let (part, after) = self.intersection_at(cursor + 1, depth);
            if after <= cursor + 1 {
                break;
            }
            parts.push(part);
            cursor = after;
        }
        if parts.len() == 1 {
            (parts.remove(0), cursor)
        } else {
            (SurfaceType::Union(parts), cursor)
        }
    }

    pub(super) fn intersection_at(&self, pos: usize, depth: usize) -> (SurfaceType, usize) {
        let (first, mut cursor) = self.postfix_at(pos, depth);
        let mut parts = vec![first];
        while self.kind(cursor) == Some(TokenKind::Amp) {
            let (part, after) = self.postfix_at(cursor + 1, depth);
            if after <= cursor + 1 {
                break;
            }
            parts.push(part);
            cursor = after;
        }
        if parts.len() == 1 {
            (parts.remove(0), cursor)
        } else {
            (SurfaceType::Intersection(parts), cursor)
        }
    }

    pub(super) fn postfix_at(&self, pos: usize, depth: usize) -> (SurfaceType, usize) {
        let (mut ty, mut cursor) = self.primary_at(pos, depth);
        while self.kind(cursor) == Some(TokenKind::LBracket)
            && self.kind(cursor + 1) == Some(TokenKind::RBracket)
        {
            ty = SurfaceType::Array(Box::new(ty));
            cursor += 2;
        }
        (ty, cursor)
    }

    pub(super) fn primary_at(&self, pos: usize, depth: usize) -> (SurfaceType, usize) {
        match self.kind(pos) {
            None => (SurfaceType::Missing, pos),
            Some(TokenKind::String | TokenKind::Number | TokenKind::BigInt) => (
                SurfaceType::Literal(self.token_text(pos).to_string()),
                pos + 1,
            ),
            Some(TokenKind::LParen) => self.paren_at(pos, depth),
            Some(TokenKind::LBracket) => self.tuple_at(pos, depth),
            Some(TokenKind::LBrace) => self.object_at(pos, depth),
            Some(TokenKind::Ident) => self.name_at(pos, depth),
            Some(_) => (self.opaque(pos, self.tokens.len()), self.tokens.len()),
        }
    }

    pub(super) fn name_at(&self, pos: usize, depth: usize) -> (SurfaceType, usize) {
        let name = self.token_text(pos).to_string();
        if name == "true" || name == "false" {
            return (SurfaceType::Literal(name), pos + 1);
        }
        let mut path = vec![name];
        let mut cursor = pos + 1;
        while self.kind(cursor) == Some(TokenKind::Dot)
            && self.kind(cursor + 1) == Some(TokenKind::Ident)
        {
            path.push(self.token_text(cursor + 1).to_string());
            cursor += 2;
        }
        let mut args = Vec::new();
        if self.kind(cursor) == Some(TokenKind::Lt) {
            let Some((read, after)) = self.arguments_at(cursor, depth) else {
                return (self.opaque(pos, self.tokens.len()), self.tokens.len());
            };
            args = read;
            cursor = after;
        }
        if path.len() == 1 && args.is_empty() && self.unbound.contains(&path[0]) {
            return (SurfaceType::Parameter(path.remove(0)), cursor);
        }
        (SurfaceType::Name { path, args }, cursor)
    }

    /// The type arguments of the `<…>` list opened at `pos`, split at top-level
    /// commas; `None` for anything the reader cannot account for.
    pub(super) fn arguments_at(
        &self,
        pos: usize,
        depth: usize,
    ) -> Option<(Vec<SurfaceType>, usize)> {
        let mut args = Vec::new();
        let mut cursor = pos + 1;
        loop {
            if self.kind(cursor)? == TokenKind::Gt {
                return None;
            }
            let (arg, after) = self.type_at(cursor, depth + 1);
            if after == cursor {
                return None;
            }
            args.push(arg);
            cursor = after;
            match self.kind(cursor) {
                Some(TokenKind::Comma) => cursor += 1,
                Some(TokenKind::Gt) => return Some((args, cursor + 1)),
                _ => return None,
            }
        }
    }

    pub(super) fn paren_at(&self, pos: usize, depth: usize) -> (SurfaceType, usize) {
        let Some(close) = self.matching_close(pos, TokenKind::LParen, TokenKind::RParen) else {
            return (self.opaque(pos, self.tokens.len()), self.tokens.len());
        };
        if self.kind(close + 1) == Some(TokenKind::Arrow) {
            let Some(parameters) = self.parameter_types(pos + 1, close, depth) else {
                return (self.opaque(pos, self.tokens.len()), self.tokens.len());
            };
            let (ret, after) = self.type_at(close + 2, depth + 1);
            return (
                SurfaceType::Function {
                    parameters,
                    ret: Box::new(ret),
                },
                after,
            );
        }
        // A parenthesised type: `(T)`, of which only one expression is modelled.
        let (inner, after) = self.type_at(pos + 1, depth + 1);
        if after == close {
            (inner, close + 1)
        } else {
            (self.opaque(pos, close + 1), close + 1)
        }
    }

    /// The parameter types of a function type's `(…)` list. Parameter names and
    /// defaults are dropped; an unannotated parameter reads as
    /// [`SurfaceType::Missing`].
    pub(super) fn parameter_types(
        &self,
        open: usize,
        close: usize,
        depth: usize,
    ) -> Option<Vec<SurfaceType>> {
        let slice = self.tokens.get(open..close)?;
        if slice.is_empty() {
            return Some(Vec::new());
        }
        let mut parameters = Vec::new();
        let mut start = 0usize;
        let mut nest = 0i32;
        for (offset, token) in slice.iter().enumerate() {
            match token.kind {
                TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace | TokenKind::Lt => {
                    nest += 1
                }
                TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace | TokenKind::Gt => {
                    nest -= 1
                }
                TokenKind::Comma if nest == 0 => {
                    parameters.push(self.parameter_type(open + start, open + offset, depth));
                    start = offset + 1;
                }
                _ => {}
            }
        }
        parameters.push(self.parameter_type(open + start, close, depth));
        Some(parameters)
    }

    /// One parameter's type: after a top-level `:`, before a top-level `=`.
    pub(super) fn parameter_type(&self, start: usize, end: usize, depth: usize) -> SurfaceType {
        if start >= end {
            return SurfaceType::Missing;
        }
        let mut nest = 0i32;
        let mut colon = None;
        let mut stop = end;
        for (offset, token) in self.tokens[start..end].iter().enumerate() {
            match token.kind {
                TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace | TokenKind::Lt => {
                    nest += 1
                }
                TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace | TokenKind::Gt => {
                    nest -= 1
                }
                TokenKind::Colon if nest == 0 => colon = colon.or(Some(start + offset)),
                TokenKind::Eq if nest == 0 && colon.is_some() => {
                    stop = start + offset;
                    break;
                }
                _ => {}
            }
        }
        let Some(colon) = colon else {
            return SurfaceType::Missing;
        };
        read_surface_type_at(&self.slice_text(colon + 1, stop), self.unbound, depth + 1)
    }

    pub(super) fn tuple_at(&self, pos: usize, depth: usize) -> (SurfaceType, usize) {
        let Some(close) = self.matching_close(pos, TokenKind::LBracket, TokenKind::RBracket) else {
            return (self.opaque(pos, self.tokens.len()), self.tokens.len());
        };
        let mut elements = Vec::new();
        let mut cursor = pos + 1;
        while cursor < close {
            if self.kind(cursor) == Some(TokenKind::Comma) {
                cursor += 1;
                continue;
            }
            let (mut element, after) = self.type_at(cursor, depth + 1);
            if after == cursor {
                return (self.opaque(pos, close + 1), close + 1);
            }
            cursor = after;
            if self.kind(cursor) == Some(TokenKind::Question) {
                // `T?` in a tuple is `T | undefined`, the union the `?` denotes.
                element = SurfaceType::Union(vec![element, undefined_name()]);
                cursor += 1;
            }
            elements.push(element);
            match self.kind(cursor) {
                Some(TokenKind::Comma) => cursor += 1,
                Some(TokenKind::RBracket) if cursor == close => {}
                _ => return (self.opaque(pos, close + 1), close + 1),
            }
        }
        (SurfaceType::Tuple(elements), close + 1)
    }

    pub(super) fn object_at(&self, pos: usize, depth: usize) -> (SurfaceType, usize) {
        let Some(close) = self.matching_close(pos, TokenKind::LBrace, TokenKind::RBrace) else {
            return (self.opaque(pos, self.tokens.len()), self.tokens.len());
        };
        let mut members = Vec::new();
        let mut cursor = pos + 1;
        while cursor < close {
            if matches!(self.kind(cursor), Some(TokenKind::Semi | TokenKind::Comma)) {
                cursor += 1;
                continue;
            }
            let Some((name, after)) = self.member_name(cursor) else {
                return (self.opaque(pos, close + 1), close + 1);
            };
            cursor = after;
            let optional = self.kind(cursor) == Some(TokenKind::Question);
            if optional {
                cursor += 1;
            }
            let (ty, method) = if self.kind(cursor) == Some(TokenKind::LParen) {
                let Some(params_close) =
                    self.matching_close(cursor, TokenKind::LParen, TokenKind::RParen)
                else {
                    return (self.opaque(pos, close + 1), close + 1);
                };
                let Some(parameters) = self.parameter_types(cursor + 1, params_close, depth) else {
                    return (self.opaque(pos, close + 1), close + 1);
                };
                if self.kind(params_close + 1) != Some(TokenKind::Colon) {
                    return (self.opaque(pos, close + 1), close + 1);
                }
                let (ret, after) = self.type_at(params_close + 2, depth + 1);
                cursor = after;
                (
                    SurfaceType::Function {
                        parameters,
                        ret: Box::new(ret),
                    },
                    true,
                )
            } else if self.kind(cursor) == Some(TokenKind::Colon) {
                let (ty, after) = self.type_at(cursor + 1, depth + 1);
                cursor = after;
                (ty, false)
            } else {
                return (self.opaque(pos, close + 1), close + 1);
            };
            members.push(SurfaceMemberShape {
                name,
                ty,
                optional,
                method,
            });
        }
        (SurfaceType::Object(members), close + 1)
    }

    pub(super) fn member_name(&self, pos: usize) -> Option<(String, usize)> {
        let kind = self.kind(pos)?;
        canonical_member_name(kind, self.token_text(pos)).map(|name| (name, pos + 1))
    }

    pub(super) fn matching_close(
        &self,
        open: usize,
        open_kind: TokenKind,
        close_kind: TokenKind,
    ) -> Option<usize> {
        let tail = self.tokens.get(open..)?;
        let mut depth = 0usize;
        for (offset, token) in tail.iter().enumerate() {
            if token.kind == open_kind {
                depth += 1;
            } else if token.kind == close_kind {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(open + offset);
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_object_member_names_use_property_key_values() {
        let ty = read_surface_type("{ 'left': number; 0x10: string }", &HashSet::new());
        let SurfaceType::Object(members) = ty else {
            panic!("the inline object remains modelled: {ty:?}");
        };
        assert_eq!(
            members
                .iter()
                .map(|member| member.name.as_str())
                .collect::<Vec<_>>(),
            ["left", "16"]
        );
    }

    #[test]
    fn an_empty_function_parameter_list_has_no_parameters() {
        assert_eq!(
            read_surface_type("() => void", &HashSet::new()),
            SurfaceType::Function {
                parameters: Vec::new(),
                ret: Box::new(SurfaceType::Name {
                    path: vec!["void".to_owned()],
                    args: Vec::new(),
                }),
            }
        );
    }
}
