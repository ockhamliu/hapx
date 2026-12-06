//! The **declaration identity** readers: which type body a resolved
//! declaration, a call result, an alias, a returned value or a written chain
//! names — the half of [`identity`](super::identity) that reads declarations
//! rather than receiver expressions.
//!
//! The `*_type_body_identity` readers here take a declaration and answer
//! `(path, identity, side)` — the declaring file and the declaration token the
//! binder keys the type body by. [`Navigation::resolved_declaration_token`],
//! [`Navigation::resolved_type_body_identity`] and
//! [`Navigation::resolved_type_name`] are the same question asked of a resolved
//! declaration, a cross-file declaration and a written type name.
//!
//! The receiver-shape readers and the [`TypeBodyClause`](super::identity::TypeBodyClause)
//! registry stay in [`identity`](super::identity), which owns the identity
//! vocabulary; this module is the declaration-reading half of that axis.
//!
//! Depends on: [`model`](super::model), [`tokens`](super::tokens),
//! [`type_syntax`](super::type_syntax), [`syntax_regions`](super::syntax_regions),
//! [`declaration_lookup`](super::declaration_lookup), [`annotation`](super::annotation),
//! [`factory`](super::factory), [`proof`](super::proof).
use super::{
    AliasWalk, AnchorTarget, Navigation, Side,
    containers::type_bodies,
    containers::type_body_at,
    declaration_lookup::symbol_of_identity,
    identity::MemberRef,
    syntax_regions::{declaration_initializer, member_body_brace},
    tokens::{identifier_chain, identifier_chain_at, matching_group_end, member_side, token_text},
    type_annotation::{
        FunctionResult, TypeAnnotation, annotation_typeof_chain, declaration_annotation,
        function_result_annotation, neutral_intersection_constituent, written_type_constituents,
        written_type_ends_before,
    },
    type_syntax::{
        ResolvedTypeName, alias_type_start, expression_end, group_owns_returns, signature_limit,
    },
};
use crate::analysis::module_graph::{LoadedModule, ResolvedDeclaration};
use crate::analysis::receiver::parameter_list_close;
use crate::analysis::symbol::SymbolKind;
use crate::syntax::{Token, TokenKind};
use crate::text::{TextPosition, TextRange};
use std::path::PathBuf;
use std::sync::Arc;

/// Whether the dotted chain ending at `chain_end` is the **whole** written type:
/// a declaration boundary follows it directly, or after one balanced
/// **type-argument** list (`Options<string>`, `Map<K, Array<V>>`).
///
/// A type argument list does not change which named body the written type
/// denotes — `Options<string>` is still an `Options` instance — so the body
/// identity can be read off the head chain. The substitution this layer does
/// not model (a generic **alias** whose body uses its parameter) fails closed
/// later, when the alias walk reaches the parameter.
fn written_chain_ends_a_type(tokens: &[Token], text: &str, chain_end: usize) -> bool {
    let mut at = chain_end + 1;
    if tokens.get(at).map(|token| token.kind) == Some(TokenKind::Lt)
        && !skip_type_arguments(tokens, &mut at)
    {
        return false;
    }
    written_type_ends_before(tokens, text, at)
}

/// Advance `at` past one balanced `< … >` type-argument list, starting at its
/// `<`. `false` for an unbalanced or empty list, so a malformed written type is
/// no proof.
fn skip_type_arguments(tokens: &[Token], at: &mut usize) -> bool {
    let mut depth = 0usize;
    while let Some(token) = tokens.get(*at) {
        match token.kind {
            TokenKind::Lt => depth += 1,
            TokenKind::Gt => {
                if depth == 0 {
                    return false;
                }
                depth -= 1;
            }
            TokenKind::GtGt => {
                if depth < 2 {
                    return false;
                }
                depth -= 2;
            }
            TokenKind::GtGtGt => {
                if depth < 3 {
                    return false;
                }
                depth -= 3;
            }
            _ => {}
        }
        *at += 1;
        if depth == 0 {
            return true;
        }
    }
    false
}

/// Whether a bare written type name is one the type system settles **without**
/// a declaration this layer could read: the neutral widening names
/// ([`neutral_intersection_constituent`]) and the tops/bottoms an object
/// literal can never be a member-bearing body of. Such a name contributes no
/// type body to a contextual-type answer, and it is *not* an unreadable shape —
/// the distinction between "provably no body" and "may be the caller's body" is
/// what keeps a refusal honest.
fn neutral_written_type(written: &str) -> bool {
    neutral_intersection_constituent(written)
        || matches!(written, "any" | "never" | "null" | "undefined")
}

impl<'a> Navigation<'a> {
    /// The declaration a **type name** at `index` of `module` binds, when this
    /// layer can name it: the file's own `type X = …` alias (as the first token
    /// of the aliased type) or a **type parameter**. A name that resolves to any
    /// other declaration, and one that resolves to nothing at all, is
    /// [`ResolvedTypeName::Other`] — the caller keeps failing closed for it.
    pub(super) fn resolved_type_name(
        &self,
        file: &LoadedModule,
        tokens: &[Token],
        index: usize,
    ) -> Option<ResolvedTypeName> {
        let written = token_text(file.document.text(), tokens[index].range);
        let AnchorTarget::Local { path, name_range } =
            self.anchor_target(file, written, tokens[index].range.start())?
        else {
            return Some(ResolvedTypeName::Other);
        };
        if path != file.path {
            return Some(ResolvedTypeName::Other);
        }
        let symbol = symbol_of_identity(file, tokens[index].range.start(), name_range)?;
        match symbol.kind {
            SymbolKind::TypeAlias => {
                let declaration = tokens.iter().position(|token| token.range == name_range)?;
                Some(ResolvedTypeName::Alias {
                    declaration: name_range,
                    start: alias_type_start(tokens, declaration)?,
                })
            }
            SymbolKind::TypeParameter => Some(ResolvedTypeName::TypeParameter),
            _ => Some(ResolvedTypeName::Other),
        }
    }

    /// The type body the member `name` of the body at `(path, identity)`
    /// produces, reading the member's own declaration in the body's file: its
    /// annotation or initializer for a value read (`h.box`), its result for a
    /// call (`h.get()`). `None` for a body the table cannot load, for a member
    /// the body does not declare on `side`, and for a member whose declaration
    /// proves nothing this layer can read.
    ///
    /// The **side** is the caller's: a member read of a *value* reads the
    /// instance side (`h.box` never names `Box`'s static `box`), while a
    /// class-name receiver (`Ctor.make()`) and `this` in a static element read
    /// the static one. A body whose member side cannot be read keeps failing
    /// closed rather than answering the wrong symbol
    /// (`R0-MEMBER-THIS-STATIC-SCOPE`). [`Navigation::member_read_type_bodies`]
    /// is the plural caller: it reads the member in every body a union value
    /// produces, so the several bodies travel rather than the first one.
    pub(super) fn member_type_body_identity(
        &self,
        file: &Arc<LoadedModule>,
        member: MemberRef<'_>,
        called: bool,
        depth: usize,
    ) -> Option<(PathBuf, TextRange, Side)> {
        let module = match member.path == file.path {
            true => Arc::clone(file),
            false => self.graph.load(member.path)?,
        };
        let body = type_bodies(&module)
            .into_iter()
            .find(|candidate| candidate.identity == member.identity)?;
        let tokens = self.tokens(&module);
        let text = module.document.text();
        let direct = body.children.iter().find(|child| {
            child.name == member.name && member_side(&tokens, text, child) == Some(member.side)
        });
        let (module, name_range) = if let Some(declaration) = direct {
            let name_range = declaration.name_range;
            (module, name_range)
        } else {
            let (path, identity) = self.inherited_member_identity(
                &module,
                &tokens,
                body,
                member.name,
                member.side,
                depth,
            )?;
            (self.graph.load(&path)?, identity)
        };
        let tokens = self.tokens(&module);
        let text = module.document.text();
        let declaration = tokens.iter().position(|token| token.range == name_range)?;
        if called {
            return self.declaration_result_type_body_identity(
                &module,
                &tokens,
                declaration,
                depth,
            );
        }
        if let Some((_, annotation_end)) = declaration_annotation(&tokens, text, declaration) {
            return self
                .chain_type_body_identity(&module, &tokens, annotation_end, depth + 1)
                .map(|(path, identity, _)| (path, identity, Side::Instance));
        }
        let initializer_end = declaration_initializer(&tokens, text, declaration)?;
        self.value_type_body_identity(&module, &tokens, initializer_end, depth + 1)
    }

    /// The type body the **result** of the function-like declaration whose name
    /// token is at `declaration` of `module` produces: its return annotation
    /// (`function make(): Box`), or — when it has none — the type body **every**
    /// `return` of its own body produces
    /// ([`Self::return_value_type_body_identity`]): `function infer() { return
    /// new Box(); }`. A **value declarator** whose initializer is a whole
    /// function-like expression is read the same way, through that expression's
    /// own annotation or body
    /// ([`Self::initializer_function_like_result_type_body_identity`]):
    /// `const make = () => new Box();`, `const make = function () { return new
    /// Box(); }` (`R0-MEMBER-FACTORY-EXPRESSION`).
    ///
    /// `None` for a declaration that is no function-like signature, for one
    /// whose returns disagree or cannot be read, for one with no `return` at
    /// all, and for a declaration whose direct call hands out a **wrapper**
    /// ([`FunctionResult::Wrapped`]): its result is the promise, array or tuple
    /// around the annotation or the `return`, and this layer models no wrapper,
    /// so neither is the call's type
    /// (`R0-MEMBER-ASYNC-DECLARATION-RESULT`). A
    /// `declare function opaque(): Box;` is read through its annotation,
    /// exactly as the reference reads it.
    ///
    /// A **declarator alias** — `const f = makeHolder; f()` — is read a hop
    /// further ([`Self::aliased_result_type_body_identity`]).
    ///
    /// The value-export route asks this reader of an **export row's own
    /// declaration** to decide whether an importer's `make().member` spelling is
    /// enumerable: the far file's proof reaches the same declaration
    /// through its import binding, so the two questions share this one entry.
    pub(super) fn declaration_result_type_body_identity(
        &self,
        module: &Arc<LoadedModule>,
        tokens: &[Token],
        declaration: usize,
        depth: usize,
    ) -> Option<(PathBuf, TextRange, Side)> {
        if depth > Self::EXPRESSION_DEPTH {
            return None;
        }
        let text = module.document.text();
        match function_result_annotation(tokens, text, declaration) {
            FunctionResult::Annotated(TypeAnnotation::Chain(end)) => {
                return self.annotated_chain_result_type_body_identity(module, tokens, end, depth);
            }
            // An annotation is present but this single-body answer cannot read
            // it — a union, an intersection and a conditional type are read by
            // [`Self::annotated_result_type_body_identity`], and the body's own
            // `return` is **not** the value's type: `function make(): Box[] {
            // return new Box(); }` hands out an array, and falling back to the
            // return would prove an instance the declaration denies.
            FunctionResult::Annotated(_) => return None,
            // A declaration whose call result is a **wrapper** — its `async`
            // modifier's promise, an explicit `Promise<T>`, a `T[]`/tuple
            // annotation — hands out the wrapper, not the annotated body, so
            // neither the annotation nor the body's own `return` is the call's
            // type. This layer models no wrapper, so the entry fails closed
            // before the inferred-`return` fallback reads a body the declaration
            // denies (`R0-MEMBER-ASYNC-DECLARATION-RESULT`).
            FunctionResult::Wrapped => return None,
            FunctionResult::NoAnnotation => {}
        }
        if let Some(close) = parameter_list_close(tokens, declaration) {
            let limit = signature_limit(tokens, close + 1);
            let (open, body_close) = member_body_brace(tokens, close + 1, limit)?;
            return self.return_value_type_body_identity(
                module,
                tokens,
                open,
                body_close,
                depth + 1,
            );
        }
        // A **value declarator** or **object literal property value**: a
        // declaration with no signature of its own may still hold a whole
        // function-like expression, whose result is the declaration's result
        // (`R0-MEMBER-FACTORY-EXPRESSION`). An object literal property value
        // (`make: (): Box => new Box()`) is read the same way.
        // A **declarator alias** (`const f = makeHolder`): its value is the
        // declaration the initializer's name resolves to, so the call result is
        // that declaration's result (`R0-MEMBER-RECEIVER-TYPE-INFERENCE`). The
        // alias branch is the fallback of the value declarator above.
        self.initializer_function_like_result_type_body_identity(module, tokens, declaration, depth)
            .or_else(|| self.aliased_result_type_body_identity(module, tokens, declaration, depth))
    }

    /// The type body the **aliased type** that starts at `start` produces: a
    /// plain type-name chain (the body's **instance**), a `typeof C` chain (the
    /// class object's static side), or another `type X = …` alias of the same
    /// file, followed one more step. `None` for every other shape — including an
    /// aliased array, generic argument, union or intersection, which is no
    /// single body this reader may name.
    ///
    /// The boundary check is what keeps `type Alias = Box[]` from reading as
    /// `Box`: a chain the annotation continues past is not the whole aliased
    /// type.
    pub(super) fn aliased_type_body_identity(
        &self,
        module: &Arc<LoadedModule>,
        tokens: &[Token],
        start: usize,
        depth: usize,
    ) -> Option<(PathBuf, TextRange, Side)> {
        if depth > Self::EXPRESSION_DEPTH {
            return None;
        }
        if tokens.get(start)?.kind != TokenKind::Ident {
            return None;
        }
        let text = module.document.text();
        let written = token_text(text, tokens[start].range);
        let (chain_start, chain_end) = match written {
            "typeof" => {
                tokens.get(start + 1)?;
                identifier_chain_at(tokens, start + 1)
            }
            _ => identifier_chain_at(tokens, start),
        };
        if chain_start != start + usize::from(written == "typeof") {
            return None;
        }
        if !written_type_ends_before(tokens, text, chain_end + 1) {
            return None;
        }
        let side = match written {
            "typeof" => Side::Static,
            _ => Side::Instance,
        };
        if let Some((path, identity, _)) =
            self.chain_type_body_identity(module, tokens, chain_end, depth + 1)
        {
            return Some((path, identity, side));
        }
        if written == "typeof" {
            return None;
        }
        // Another alias step (`type A2 = Other; type Alias = A2`).
        match self.resolved_type_name(module, tokens, chain_start)? {
            ResolvedTypeName::Alias { start, .. } => {
                self.aliased_type_body_identity(module, tokens, start, depth + 1)
            }
            ResolvedTypeName::TypeParameter | ResolvedTypeName::Other => None,
        }
    }

    /// The type body **every** `return` of the function body braced by `open`
    /// and `close` produces, or `None` when the returns disagree, when one of
    /// them cannot be read, or when the body has none.
    ///
    /// The walk is scoped to the function's own returns: a `return` inside a
    /// nested function-like body, an arrow's block body, an object literal, a
    /// nested type body or a `static { … }` block belongs to that construct and
    /// is skipped ([`group_owns_returns`]), so a nested function's result is
    /// never read as the factory's. `(`/`[` groups are skipped whole for the
    /// same reason — a bare `return` cannot sit directly in one.
    pub(super) fn return_value_type_body_identity(
        &self,
        module: &Arc<LoadedModule>,
        tokens: &[Token],
        open: usize,
        close: usize,
        depth: usize,
    ) -> Option<(PathBuf, TextRange, Side)> {
        let text = module.document.text();
        let mut found: Option<(PathBuf, TextRange, Side)> = None;
        let mut index = open + 1;
        while index < close {
            // A group's own `return`s are the enclosing function's; a
            // function-like body's, an object literal's and a nested type
            // body's are not ([`group_owns_returns`]).
            let skip = match tokens[index].kind {
                TokenKind::LParen | TokenKind::LBracket => true,
                TokenKind::LBrace => group_owns_returns(tokens, text, index, &module.braces),
                _ => false,
            };
            if skip {
                let end = matching_group_end(tokens, index)?;
                if end >= close {
                    break;
                }
                index = end + 1;
                continue;
            }
            if tokens[index].kind == TokenKind::Ident
                && token_text(text, tokens[index].range) == "return"
            {
                let end = expression_end(tokens, index + 1)?;
                if end >= close {
                    return None;
                }
                let body = self.value_type_body_identity(module, tokens, end, depth + 1)?;
                match &found {
                    Some(previous) if *previous != body => return None,
                    _ => found = Some(body),
                }
            }
            index += 1;
        }
        found
    }

    /// The declaration the name `written`, written at `offset` of `file`,
    /// resolves to, as the module it is declared in and the token index of its
    /// name there: the file's own declaration, or — through an import binding
    /// that resolves — the declaration of the module it was imported from.
    ///
    /// `None` for a name the file neither declares nor imports, and for one
    /// whose import does not resolve: a receiver this layer cannot name keeps
    /// failing closed.
    pub(super) fn resolved_declaration_token(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        written: &str,
        offset: TextPosition,
    ) -> Option<(Arc<LoadedModule>, Arc<[Token]>, usize)> {
        if let Some(declaration) = self.declaration_token_index(file, tokens, written, offset) {
            return Some((Arc::clone(file), self.tokens(file), declaration));
        }
        let binding = file
            .tree
            .imports
            .iter()
            .find(|binding| binding.binding == written)?;
        let resolved = self
            .semantics()
            .import_binding_answer(file, binding)
            .resolved?;
        let module = self.graph.load(&resolved.path)?;
        let tokens = self.tokens(&module);
        let declaration = tokens
            .iter()
            .position(|token| token.range == resolved.name_range)?;
        Some((module, tokens, declaration))
    }

    /// The type body the dotted chain ending at `end` names, as its declaring
    /// path, identity and side ([`Self::chain_type_body`]'s cross-file answer).
    pub(super) fn chain_type_body_identity(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        end: usize,
        depth: usize,
    ) -> Option<(PathBuf, TextRange, Side)> {
        let (start, last) = identifier_chain(tokens, end)?;
        match (last - start) / 2 + 1 {
            2 => self
                .resolved_namespace_member_type_body(file, tokens, start, last)
                .map(|(path, identity)| (path, identity, Side::Static)),
            1 => {
                let written = token_text(file.document.text(), tokens[start].range);
                self.declaration_type_body_identity(file, tokens, start, written, depth)
            }
            _ => None,
        }
    }

    /// The type body the name at `index` binds, as its declaring path, identity
    /// and side: the declaration itself when it is one, or the body a
    /// declarator's annotation, initializer or class expression proves — in this
    /// file or, through an import binding, in the file it was imported from.
    pub(super) fn declaration_type_body_identity(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        index: usize,
        written: &str,
        depth: usize,
    ) -> Option<(PathBuf, TextRange, Side)> {
        match self.anchor_target(file, written, tokens[index].range.start()) {
            Some(AnchorTarget::Local { path, name_range }) if path == file.path => {
                if let Some(body) = type_body_at(file, name_range) {
                    return Some((path, body.identity, Side::Static));
                }
                if self.is_sdk_declaration(&path)
                    && let Some(body) = self.sdk_type_body_identity(file, name_range)
                {
                    return Some(body);
                }
                // `>` — the other guards in this family's convention: this
                // check runs **before** the one hop the annotation and the
                // initializer each charge, so `>=` spent the
                // [`Self::EXPRESSION_DEPTH`] budget a level early. An annotated
                // local read one hop deeper than a namespace member of the same
                // shape (`let w: window.Window; w.getAvoidArea()`) then failed
                // closed while its imported-class sibling resolved.
                if depth > Self::EXPRESSION_DEPTH {
                    return None;
                }
                let declaration = tokens.iter().position(|token| token.range == name_range)?;
                if let Some((_, annotation_end)) =
                    annotation_typeof_chain(tokens, file.document.text(), declaration)
                {
                    return self
                        .chain_type_body_identity(file, tokens, annotation_end, depth + 1)
                        .map(|(path, identity, _)| (path, identity, Side::Static));
                }
                if let Some((_, annotation_end)) =
                    declaration_annotation(tokens, file.document.text(), declaration)
                {
                    return self
                        .chain_type_body_identity(file, tokens, annotation_end, depth + 1)
                        .map(|(path, identity, _)| (path, identity, Side::Instance));
                }
                let initializer_end =
                    declaration_initializer(tokens, file.document.text(), declaration)?;
                self.value_type_body_identity(file, tokens, initializer_end, depth + 1)
            }
            Some(AnchorTarget::Local { path, name_range }) if self.is_sdk_declaration(&path) => {
                let module = self.graph.load(&path)?;
                self.sdk_type_body_identity(&module, name_range)
            }
            // The name is an import binding: the body is the resolved
            // declaration's own — a class of that file, or the declarator that
            // holds a class expression there. Either way the binding names the
            // **class object**, its static side.
            Some(AnchorTarget::Imported {
                resolved: Some(resolved),
                ..
            }) => self
                .resolved_type_body_identity(&resolved)
                .map(|(path, identity)| (path, identity, Side::Static)),
            _ => None,
        }
    }

    fn sdk_type_body_identity(
        &self,
        module: &Arc<LoadedModule>,
        name_range: TextRange,
    ) -> Option<(PathBuf, TextRange, Side)> {
        if let Some(body) = type_body_at(module, name_range) {
            return Some((module.path.clone(), body.identity, Side::Static));
        }
        let semantics = self.semantics();
        let surface = semantics.surface();
        let alias = surface.declaration_at(module, name_range)?;
        if alias.kind != crate::syntax::ItemKind::TypeAlias {
            return None;
        }
        let (ty, scope) = surface.scoped_alias_type(&alias);
        let crate::analysis::sdk_surface::SurfaceType::Name { path, args } = ty else {
            return None;
        };
        if !args.is_empty() {
            return None;
        }
        let target = surface.resolve_name_in(&scope, &path.join("."))?;
        let body = type_body_at(&target.module, target.name_range)?;
        Some((target.module.path.clone(), body.identity, Side::Instance))
    }

    /// The type body a resolved cross-file declaration leads: the declaration
    /// itself when it is a type body, or the class-expression body the
    /// declarator holds (`export const C = class { … }`).
    fn resolved_type_body_identity(
        &self,
        resolved: &ResolvedDeclaration,
    ) -> Option<(PathBuf, TextRange)> {
        let declaring = self.graph.load(&resolved.path)?;
        if let Some(body) = type_body_at(&declaring, resolved.name_range) {
            return Some((resolved.path.clone(), body.identity));
        }
        let tokens = self.tokens(&declaring);
        self.declaration_class_expression_body(&declaring, &tokens, resolved.name_range)
            .map(|body| (resolved.path.clone(), body.identity))
    }

    /// Every type body a **written type** at `start` proves, in source order:
    /// one body for a single type, each constituent's body for a union or an
    /// intersection, and no body for a name the type system already settles
    /// without one (`unknown`, a primitive). `None` when the written type may
    /// name a type body this reader cannot pin — the fail-closed answer the
    /// caller turns into a refusal.
    ///
    /// The walk is the contextual-type half of: the written type of
    /// an object literal's context (a declarator annotation or a provable
    /// assignment target) is resolved to the bodies its keys may belong to, and
    /// a `type X = …` alias step is followed under [`AliasWalk`] — keyed on the
    /// alias declaration's own site, so a legal chain reads on and a cycle
    /// fails closed exactly as it does in [`Self::value_producing_type_start`]
    ///
    /// A constituent this reader does not model — a conditional type, a mapped
    /// type, a function type, an alien generic — also answers `None`, because
    /// it may produce the caller's body. The caller must refuse rather than
    /// guess `Some(vec![])`: an empty answer means "provably no type body", not
    /// "unreadable".
    pub(super) fn written_type_bodies(
        &self,
        module: &Arc<LoadedModule>,
        tokens: &[Token],
        start: usize,
        walk: &mut AliasWalk,
    ) -> Option<Vec<(PathBuf, TextRange)>> {
        let text = module.document.text();
        // An **inline object type** (`const opts: { payment: string } = …`) has
        // its own anonymous symbol for every key: it names no type body this
        // layer could compare with the member, and it is provably *not* the
        // member's body — an empty answer, never an unreadable one (
        // review: the unrelated literal must not refuse the member's rename).
        if tokens.get(start)?.kind == TokenKind::LBrace {
            return Some(Vec::new());
        }
        if tokens.get(start)?.kind != TokenKind::Ident {
            return None;
        }
        if let Some((_, ends)) = written_type_constituents(tokens, start) {
            let mut bodies = Vec::new();
            for end in ends {
                let (chain_start, _) = identifier_chain_at(tokens, end);
                if neutral_written_type(token_text(text, tokens[end].range)) {
                    continue;
                }
                let resolved = self.written_chain_bodies(module, tokens, chain_start, walk)?;
                for body in resolved {
                    if !bodies.contains(&body) {
                        bodies.push(body);
                    }
                }
            }
            return Some(bodies);
        }
        let (chain_start, chain_end) = identifier_chain_at(tokens, start);
        if chain_start != start || !written_chain_ends_a_type(tokens, text, chain_end) {
            return None;
        }
        if neutral_written_type(token_text(text, tokens[start].range)) {
            return Some(Vec::new());
        }
        let bodies = self.written_chain_bodies(module, tokens, start, walk)?;
        Some(bodies)
    }

    /// [`Self::written_type_bodies`] for one dotted chain of the written type:
    /// the body the chain names, or the bodies a `type X = …` alias it resolves
    /// to stands for.
    pub(super) fn written_chain_bodies(
        &self,
        module: &Arc<LoadedModule>,
        tokens: &[Token],
        start: usize,
        walk: &mut AliasWalk,
    ) -> Option<Vec<(PathBuf, TextRange)>> {
        let text = module.document.text();
        let (_, chain_end) = identifier_chain_at(tokens, start);
        if let Some((path, identity, _)) =
            self.chain_type_body_identity(module, tokens, chain_end, 0)
        {
            return Some(vec![(path, identity)]);
        }
        let written = token_text(text, tokens[start].range);
        match self.anchor_target(module, written, tokens[start].range.start())? {
            AnchorTarget::Local { path, name_range } if path == module.path => {
                let symbol = symbol_of_identity(module, tokens[start].range.start(), name_range)?;
                if symbol.kind != SymbolKind::TypeAlias {
                    return None;
                }
                let declaration = tokens.iter().position(|token| token.range == name_range)?;
                let aliased = alias_type_start(tokens, declaration)?;
                if !walk.enter((path, name_range)) {
                    return None;
                }
                let answer = self.written_type_bodies(module, tokens, aliased, walk);
                walk.leave();
                answer
            }
            AnchorTarget::Imported {
                resolved: Some(resolved),
                ..
            } => {
                let declaring = self.graph.load(&resolved.path)?;
                let declaring_tokens = self.tokens(&declaring);
                let symbol = symbol_of_identity(
                    &declaring,
                    resolved.name_range.start(),
                    resolved.name_range,
                )?;
                if symbol.kind != SymbolKind::TypeAlias {
                    return None;
                }
                let declaration = declaring_tokens
                    .iter()
                    .position(|token| token.range == resolved.name_range)?;
                let aliased = alias_type_start(&declaring_tokens, declaration)?;
                if !walk.enter((resolved.path.clone(), resolved.name_range)) {
                    return None;
                }
                let answer = self.written_type_bodies(&declaring, &declaring_tokens, aliased, walk);
                walk.leave();
                answer
            }
            _ => None,
        }
    }
}
