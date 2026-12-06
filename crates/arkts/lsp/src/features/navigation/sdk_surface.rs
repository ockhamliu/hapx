//! The SDK's own surface in the caret entry: the ArkUI component callees, the
//! member a **projected receiver expression** names when the SDK declares it,
//! and the predicate for SDK-owned declaration files.
//!
//! [`Navigation::arkui_ambient_component_callee`] answers the callee of an
//! **ArkUI component call** the SDK declares ambiently: only an ambient name
//! reaches it, so every other callee keeps the historical answer. A component
//! with a trailing block is a lowered ArkUI HIR component
//! ([`Navigation::arkui_hir_component_callee`]); a **bodyless** call is the
//! ArkUI shape only when the call ends the identifier's expression — an object
//! literal's method is followed by its own body block, so that shape stays a
//! property name.
//!
//! [`Navigation::expression_member_identity`] reads a projected receiver
//! expression step by step through the shared SDK surface
//! ([`SdkSurface::member_of_expression`]): a bare name (`hilog`,
//! `ohos.ability`) resolves its declaration group, a call (`Text('x')`)
//! continues into its declared call signature's return type, and a property
//! access (`…id('a')`) continues into the member's declared type — with the
//! generic heritage of `CommonMethod<T>` substituted, so
//! `Text('x').id('a').fontSize` reaches `TextAttribute.fontSize` even though
//! `id` is inherited from another file. Nothing here spells a component,
//! attribute or enum name; the `<Name>Attribute` convention the previous
//! helpers used is gone. It answers `None` for a token that is not a property
//! access, for an expression the walk does not model (`this`, a reserved word,
//! an unresolved head), and — fail closed — for a member the **SDK does not
//! own**.
//!
//! Depends on: [`tokens`](super::tokens), [`declaration_lookup`](super::declaration_lookup),
//! [`syntax_regions`](super::syntax_regions).

mod helpers;

use super::{
    AnchorTarget, EditShape, Navigation, Occurrence, Qualified, Role,
    contextual::implicit_attribute_base,
    qualified::QualifiedCaret,
    record_arkui_component_surface_file,
    tokens::{
        is_property_access, matching_group_end, matching_group_start, receiver_end,
        receiver_is_construction,
    },
};
use crate::analysis::module_graph::LoadedModule;
use crate::analysis::sdk_surface::{SdkSurface, SurfaceMember, SurfaceType};
use crate::syntax::{Token, TokenKind};
use crate::text::{TextPosition, TextRange};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use self::helpers::{
    call_argument_count, declaration_annotation_owner, declaration_type_owner, inferred_type_owner,
    member_call_result_type, nullable_constituent, token_text_for_range,
};

struct MemberQuery<'a> {
    index: usize,
    receiver_end: usize,
    name: &'a str,
    depth: usize,
}

impl<'a> Navigation<'a> {
    /// Whether the identifier token at `index` is the callee of an **ArkUI
    /// component call** the SDK declares ambiently.
    ///
    /// A component call is an identifier followed by `(`. Only an **ambient**
    /// name reaches this rule: every other callee keeps the historical answer,
    /// so the change is confined to the SDK's own component names. A component
    /// with a trailing block is a lowered ArkUI HIR component
    /// ([`Self::arkui_hir_component_callee`]); a **bodyless** call is the ArkUI
    /// shape only when the call ends the identifier's expression — an object
    /// literal's method is followed by its own body block, so that shape stays
    /// a property name.
    pub(super) fn arkui_ambient_component_callee(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        index: usize,
        name: &str,
    ) -> bool {
        if tokens.get(index + 1).map(|token| token.kind) != Some(TokenKind::LParen) {
            return false;
        }
        if self.graph.resolve_ambient(name).is_none() {
            return false;
        }
        let Some(close) = matching_group_end(tokens, index + 1) else {
            return false;
        };
        if tokens.get(close + 1).map(|token| token.kind) != Some(TokenKind::LBrace) {
            return true;
        }
        if self.arkui_hir_component_callee(file, tokens, index) {
            return true;
        }
        // An object literal's method body, not the end of a call.
        tokens.get(close + 1).map(|token| token.kind) != Some(TokenKind::LBrace)
    }

    /// Whether the identifier token at `index` is a component callee in the
    /// published file's ArkUI parse (a component written with a trailing block).
    fn arkui_hir_component_callee(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        index: usize,
    ) -> bool {
        let Some(file_id) = self.snapshot.file_id_for_path(&file.path) else {
            return false;
        };
        let ranges = {
            let cached = self.arkui_component_callees.borrow();
            cached.get(&file_id).cloned()
        };
        let ranges = ranges.unwrap_or_else(|| {
            record_arkui_component_surface_file();
            let found = Rc::new(
                crate::analysis::arkui::arkui_component_callee_ranges_in_published_file(
                    self.snapshot,
                    file_id,
                ),
            );
            self.arkui_component_callees
                .borrow_mut()
                .insert(file_id, found.clone());
            found
        });
        ranges.contains(&tokens[index].range)
    }

    /// The member a **projected receiver expression** names, when the SDK
    /// declares it.
    ///
    /// The receiver expression's tokens are projected step by step by the
    /// shared SDK surface ([`SdkSurface::member_of_expression`]): a bare name
    /// (`hilog`, `ohos.ability`) resolves its declaration group, a call
    /// (`Text('x')`) continues into its declared call signature's return type,
    /// and a property access (`…id('a')`) continues into the member's declared
    /// type — with the generic heritage of `CommonMethod<T>` substituted, so
    /// `Text('x').id('a').fontSize` reaches `TextAttribute.fontSize` even
    /// though `id` is inherited from another file. Nothing here spells a
    /// component, attribute or enum name; the `<Name>Attribute` convention the
    /// previous two helpers used is gone.
    ///
    /// A local `@Extend` or `@Styles` call is answered by its project function
    /// before SDK member projection. Remaining projected members must be
    /// SDK-owned, so this narrower identity never widens rename or references
    /// into ordinary project declarations.
    ///
    /// `None` for a token that is not a property access, for an expression the
    /// walk does not model (`this`, a reserved word, an unresolved head), and
    /// for an expression whose projected type declares no member of the name.
    pub(super) fn expression_member_identity(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        index: usize,
        name: &str,
    ) -> Option<(PathBuf, TextRange)> {
        if !is_property_access(tokens, index) {
            return None;
        }
        let receiver_end = receiver_end(index)?;
        let surface = SdkSurface::with_cache(self.snapshot, &self.graph, self.sdk_modules.clone());
        if let Some(declaration) =
            surface.local_attribute_call_declaration(file, file.document.text(), tokens, index)
        {
            return Some((declaration.module.path.clone(), declaration.name_range));
        }
        let member = self.surface_member_at(
            &surface,
            file,
            tokens,
            MemberQuery {
                index,
                receiver_end,
                name,
                depth: 0,
            },
        )?;
        if !self.is_sdk_declaration(&member.declaration.module.path) {
            return None;
        }
        Some((
            member.declaration.module.path.clone(),
            member.declaration.name_range,
        ))
    }

    /// The broadened expression projection used only when the ordinary
    /// definition anchor has no answer. Definition may cross into a project
    /// declaration, while rename and references keep the narrower SDK-owned
    /// identity from [`Self::expression_member_identity`].
    pub(crate) fn definition_expression_member_occurrence(
        &self,
        uri: &str,
        offset: TextPosition,
    ) -> Option<Occurrence> {
        let file = self.graph.load_uri(uri)?;
        let tokens = self.tokens(&file);
        let index = tokens
            .iter()
            .position(|token| token.range.start() <= offset && offset < token.range.end())?;
        if !is_property_access(&tokens, index) {
            return None;
        }
        let namespace = file.namespaces.namespace_at(offset);
        if matches!(
            self.qualified_namespace(&file, offset, namespace),
            Qualified::Unresolved
        ) || matches!(
            self.imported_qualified_member(&file, offset, namespace),
            QualifiedCaret::HiddenValue | QualifiedCaret::Unproven
        ) {
            return None;
        }
        let name = token_text_for_range(file.document.text(), tokens[index].range)?;
        let receiver_end = receiver_end(index)?;
        if self.receiver_initializer_is_callable(&file, &tokens, receiver_end) {
            return None;
        }
        let surface = SdkSurface::with_cache(self.snapshot, &self.graph, self.sdk_modules.clone());
        if surface.expression_wraps_its_result(&file, file.document.text(), &tokens, receiver_end) {
            return None;
        }
        let projection =
            surface.project_expression(&file, file.document.text(), &tokens, receiver_end);
        if let Some(file_id) = self.snapshot.file_id_for_path(&file.path) {
            let end = tokens[receiver_end].range.end();
            if let Some(inferred) = crate::analysis::infer::expr_type_in_file(
                self.snapshot,
                file_id,
                TextPosition::new(u32::from(end).checked_sub(1)?),
            ) {
                let display = inferred.display.trim();
                if (inferred.is_recovery && projection.is_none())
                    || display.starts_with("Promise<")
                    || display.ends_with("[]")
                {
                    return None;
                }
            }
        }
        if projection.as_ref().is_some_and(|projection| {
            matches!(
                projection.ty,
                SurfaceType::Union(_) | SurfaceType::Intersection(_)
            )
        }) {
            return None;
        }
        if let Some(declaration) =
            surface.local_attribute_call_declaration(&file, file.document.text(), &tokens, index)
        {
            return Some(Occurrence {
                uri: declaration.module.uri.clone(),
                range: declaration.name_range,
                role: Role::Declaration,
                renamable: false,
                text: name.to_string(),
                edit: EditShape::Plain,
            });
        }
        let member = self.surface_member_at(
            &surface,
            &file,
            &tokens,
            MemberQuery {
                index,
                receiver_end,
                name,
                depth: 0,
            },
        )?;
        Some(Occurrence {
            uri: member.declaration.module.uri.clone(),
            range: member.declaration.name_range,
            role: Role::Declaration,
            renamable: false,
            text: name.to_string(),
            edit: EditShape::Plain,
        })
    }

    /// The full SDK member reached through an omitted `@Extend`/`@Styles`
    /// receiver. The proof is the same one navigation uses for its declaration
    /// identity; returning the projected member keeps the instantiated owner and
    /// overload set available to hover. `allow_closed` is the occurrence scan's
    /// opt-in: a published closed file has no caret, so no navigation query needs
    /// it.
    pub(crate) fn implicit_attribute_member(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        index: usize,
        name: &str,
        allow_closed: bool,
    ) -> Option<SurfaceMember> {
        let surface = SdkSurface::with_cache(self.snapshot, &self.graph, self.sdk_modules.clone());
        let base =
            implicit_attribute_base(self.snapshot, &surface, file, tokens, index, allow_closed)?;
        let member = surface.implicit_attribute_member(file, &base, name)?;
        self.is_sdk_declaration(&member.declaration.module.path)
            .then_some(member)
    }

    /// Resolve the declaration of `name` on the expression ending at
    /// `receiver_end`, following a call result when the receiver is itself a
    /// call.
    ///
    /// The declaration is retained until the consumer reads its identity. That
    /// is what lets a subsequent chain segment continue through the callable's
    /// declared result without re-resolving a name and guessing its type.
    fn surface_member_at(
        &self,
        surface: &SdkSurface<'_, '_>,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        query: MemberQuery<'_>,
    ) -> Option<SurfaceMember> {
        let MemberQuery {
            index,
            receiver_end,
            name,
            depth,
        } = query;
        if depth > Self::EXPRESSION_DEPTH {
            return None;
        }
        if let Some(member) =
            surface.member_of_expression(file, file.document.text(), tokens, receiver_end, name)
        {
            return Some(member);
        }
        if let Some(member) =
            implicit_attribute_base(self.snapshot, surface, file, tokens, index, false)
                .and_then(|base| surface.implicit_attribute_member(file, &base, name))
        {
            return Some(member);
        }
        if let Some(member) =
            self.declared_receiver_member_identity(surface, file, tokens, receiver_end, name)
        {
            return Some(member);
        }
        if let Some(member) =
            self.arkui_attribute_member_identity(surface, file, tokens, receiver_end, name)
        {
            return Some(member);
        }
        if let Some(member) =
            self.inferred_nominal_member_identity(surface, file, tokens, receiver_end, name)
        {
            return Some(member);
        }
        if let Some(member) =
            self.inferred_ambient_member_identity(surface, file, tokens, receiver_end, name)
        {
            return Some(member);
        }
        self.call_result_member_at(surface, file, tokens, receiver_end, name, depth + 1)
    }

    /// The member reached through the result of the call expression ending at
    /// `receiver_end`.
    ///
    /// The callee is resolved through the same member reader, so a chain such as
    /// `value.getDay().toString().padStart(...)` keeps each declaration and
    /// wrapper fact in order. Differing overload results or a result this layer
    /// cannot place refuse the whole chain.
    fn call_result_member_at(
        &self,
        surface: &SdkSurface<'_, '_>,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        receiver_end: usize,
        name: &str,
        depth: usize,
    ) -> Option<SurfaceMember> {
        if tokens.get(receiver_end)?.kind != TokenKind::RParen {
            return None;
        }
        let open = matching_group_start(tokens, receiver_end)?;
        let callee = open.checked_sub(1)?;
        let callee_token = tokens.get(callee)?;
        if callee_token.kind != TokenKind::Ident {
            return None;
        }
        let callee_name = token_text_for_range(file.document.text(), callee_token.range)?;
        let member = self.surface_member_at(
            surface,
            file,
            tokens,
            MemberQuery {
                index: callee,
                receiver_end: super::tokens::receiver_end(callee)?,
                name: callee_name,
                depth,
            },
        )?;
        let arguments = call_argument_count(tokens, open, receiver_end)?;
        let result = member_call_result_type(&member, arguments)?;
        let members = surface.members_of_surface_type(&member.declaration.module, &result)?;
        members.member(name).cloned()
    }

    /// A common ArkUI attribute on a custom component call.
    ///
    /// Custom components project their declared struct members, while methods
    /// such as `height`, `layoutWeight` and `onClick` come from the SDK's
    /// `CommonAttribute` face. The call's own ArkUI component classification
    /// keeps this fallback off ordinary project functions.
    fn arkui_attribute_member_identity(
        &self,
        surface: &SdkSurface<'_, '_>,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        receiver_end: usize,
        name: &str,
    ) -> Option<SurfaceMember> {
        if !self.arkui_component_chain(file, tokens, receiver_end, 0) {
            return None;
        }
        surface.implicit_attribute_member(file, "CommonAttribute", name)
    }

    /// Whether an expression ending at `end` is rooted in an ArkUI component
    /// call. Attributes return the component's attribute type, so a later
    /// attribute call can walk backwards through property accesses and trailing
    /// component bodies without borrowing an unrelated declaration.
    fn arkui_component_chain(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        end: usize,
        depth: usize,
    ) -> bool {
        if depth > Self::EXPRESSION_DEPTH {
            return false;
        }
        let Some(token) = tokens.get(end) else {
            return false;
        };
        match token.kind {
            TokenKind::RParen => {
                let Some(open) = matching_group_start(tokens, end) else {
                    return false;
                };
                let Some(callee) = open.checked_sub(1) else {
                    return false;
                };
                if tokens.get(callee).map(|token| token.kind) == Some(TokenKind::Ident) {
                    let name = token_text_for_range(file.document.text(), tokens[callee].range);
                    if name.is_some_and(|name| {
                        self.arkui_ambient_component_callee(file, tokens, callee, name)
                            || self.arkui_hir_component_callee(file, tokens, callee)
                            || self.callee_is_custom_component(file, tokens, callee)
                    }) {
                        return true;
                    }
                }
                super::tokens::receiver_end(callee).is_some_and(|receiver| {
                    self.arkui_component_chain(file, tokens, receiver, depth + 1)
                })
            }
            TokenKind::RBrace => matching_group_start(tokens, end)
                .and_then(|open| open.checked_sub(1))
                .is_some_and(|receiver| {
                    self.arkui_component_chain(file, tokens, receiver, depth + 1)
                }),
            _ => false,
        }
    }

    fn callee_is_custom_component(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        callee: usize,
    ) -> bool {
        let token = &tokens[callee];
        if token.kind != TokenKind::Ident {
            return false;
        }
        let Some(name) = token_text_for_range(file.document.text(), token.range) else {
            return false;
        };
        let (path, name_range) = match self.anchor_target(file, name, token.range.start()) {
            Some(AnchorTarget::Local { path, name_range }) => (path, name_range),
            Some(AnchorTarget::Imported {
                resolved: Some(resolved),
                ..
            }) => (resolved.path, resolved.name_range),
            _ => return false,
        };
        let Some(declaring) = self.graph.load(&path) else {
            return false;
        };
        let Some(file_id) = self.snapshot.file_id_for_path(&declaring.path) else {
            return false;
        };
        crate::analysis::arkui::component_instance_in_file(self.snapshot, file_id, name_range)
    }

    /// A member of the type written on a local receiver declaration.
    ///
    /// The module surface does not enumerate function-local bindings. Reading
    /// the binding's own annotation or `new` initializer supplies the type
    /// name, and the same surface resolves that name to its declaration.
    fn declared_receiver_member_identity(
        &self,
        surface: &SdkSurface<'_, '_>,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        receiver_end: usize,
        name: &str,
    ) -> Option<SurfaceMember> {
        let receiver_token = tokens.get(receiver_end)?;
        if receiver_token.kind != TokenKind::Ident {
            return None;
        }
        let receiver = token_text_for_range(file.document.text(), receiver_token.range)?;
        let target = self.anchor_target(file, receiver, receiver_token.range.start());
        let (path, name_range) = match target? {
            AnchorTarget::Local { path, name_range } => (path, name_range),
            AnchorTarget::Imported {
                resolved: Some(resolved),
                ..
            } => (resolved.path, resolved.name_range),
            AnchorTarget::Imported { resolved: None, .. } => return None,
        };
        if path == file.path {
            return self.local_declared_member(
                surface,
                file,
                tokens,
                receiver_end,
                name_range,
                name,
            );
        }
        let module = self.graph.load(&path)?;
        let declaration = surface.declaration_at(&module, name_range)?;
        self.members_with_value_type(surface, &declaration, name)
    }

    fn local_declared_member(
        &self,
        surface: &SdkSurface<'_, '_>,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        receiver_end: usize,
        name_range: TextRange,
        name: &str,
    ) -> Option<SurfaceMember> {
        let declaration = tokens.iter().position(|token| token.range == name_range)?;
        if declaration >= receiver_end {
            return None;
        }
        let text = file.document.text();
        if let Some(owner) = declaration_annotation_owner(text, tokens, declaration) {
            if let Some((start, end)) =
                super::type_annotation::declaration_annotation(tokens, text, declaration)
                && start == end
                && crate::analysis::scope::lookup_symbol(
                    &file.scope,
                    tokens[start].range.start(),
                    &owner,
                    crate::analysis::symbol::Namespace::Type,
                )
                .is_some_and(|symbol| {
                    symbol.kind == crate::analysis::symbol::SymbolKind::TypeParameter
                })
            {
                return None;
            }
            let declarations = surface.resolve_group_in(file, &owner);
            return (!declarations.is_empty())
                .then(|| surface.members_of_group(&declarations))
                .and_then(|members| members.member(name).cloned());
        }
        if super::syntax_regions::declaration_initializer_is_callable(
            self.snapshot,
            &file.path,
            tokens,
            text,
            declaration,
        ) {
            return None;
        }
        let owner = declaration_type_owner(text, tokens, declaration);
        owner
            .and_then(|owner| {
                let declarations = surface.resolve_group_in(file, &owner);
                (!declarations.is_empty())
                    .then(|| surface.members_of_group(&declarations))
                    .and_then(|members| members.member(name).cloned())
            })
            .or_else(|| surface.contextual_parameter_member(file, text, tokens, declaration, name))
            .or_else(|| {
                let initializer =
                    super::syntax_regions::declaration_initializer(tokens, text, declaration)?;
                let projection = surface.project_expression(file, text, tokens, initializer)?;
                projection
                    .members
                    .member(name)
                    .cloned()
                    .or_else(|| {
                        surface
                            .members_of_surface_type(file, &projection.ty)?
                            .member(name)
                            .cloned()
                    })
                    .or_else(|| {
                        let constituent = nullable_constituent(&projection.ty)?;
                        surface
                            .members_of_surface_type(file, constituent)?
                            .member(name)
                            .cloned()
                    })
            })
    }

    /// Whether the bare receiver resolves to a local declarator initialized by
    /// a function value. Such a member access is still a property read when the
    /// member does not exist, so it must not fall back to a same-named lexical
    /// binding.
    pub(super) fn receiver_initializer_is_callable(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        receiver_end: usize,
    ) -> bool {
        let Some(declaration) = self.receiver_initializer_declaration(file, tokens, receiver_end)
        else {
            return false;
        };
        let text = file.document.text();
        if super::syntax_regions::declaration_has_value_annotation(tokens, declaration) {
            return false;
        }
        super::syntax_regions::declaration_initializer_is_callable(
            self.snapshot,
            &file.path,
            tokens,
            text,
            declaration,
        )
    }

    /// Whether the bare receiver names a local value with an initializer.
    ///
    /// Such a member access remains a property read when the projection cannot
    /// fully type the composite expression, so it must not fall back to a
    /// same-named lexical binding.
    pub(super) fn receiver_initializer_is_value(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        receiver_end: usize,
    ) -> bool {
        let Some(declaration) = self.receiver_initializer_declaration(file, tokens, receiver_end)
        else {
            return false;
        };
        super::syntax_regions::declaration_initializer_start(
            tokens,
            file.document.text(),
            declaration,
        )
        .is_some()
    }

    fn receiver_initializer_declaration(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        receiver_end: usize,
    ) -> Option<usize> {
        let token = &tokens[receiver_end];
        if token.kind != TokenKind::Ident || is_property_access(tokens, receiver_end) {
            return None;
        }
        let text = file.document.text();
        let name = token_text_for_range(text, token.range)?;
        let AnchorTarget::Local { path, name_range } =
            self.anchor_target(file, name, token.range.start())?
        else {
            return None;
        };
        if path != file.path {
            return None;
        }
        tokens
            .iter()
            .position(|candidate| candidate.range == name_range)
    }

    fn members_with_value_type(
        &self,
        surface: &SdkSurface<'_, '_>,
        declaration: &crate::analysis::sdk_surface::SurfaceDecl,
        name: &str,
    ) -> Option<SurfaceMember> {
        surface
            .members_of(declaration)
            .member(name)
            .cloned()
            .or_else(|| {
                let value_type = surface.value_type(declaration);
                surface
                    .members_of_surface_type(&declaration.module, &value_type)?
                    .member(name)
                    .cloned()
            })
            .or_else(|| self.initializer_member(surface, declaration, name))
    }

    /// A module-scoped value can carry its nominal type in an initializer
    /// rather than an annotation (`export const api = new Api()`). Project the
    /// initializer in its own declaring module and read the requested member,
    /// exactly as a local unannotated declarator does.
    fn initializer_member(
        &self,
        surface: &SdkSurface<'_, '_>,
        declaration: &crate::analysis::sdk_surface::SurfaceDecl,
        name: &str,
    ) -> Option<SurfaceMember> {
        let tokens = self.tokens(&declaration.module);
        let text = declaration.module.document.text();
        let index = tokens
            .iter()
            .position(|token| token.range == declaration.name_range)?;
        if super::syntax_regions::declaration_initializer_is_callable(
            self.snapshot,
            &declaration.module.path,
            &tokens,
            text,
            index,
        ) {
            return None;
        }
        let initializer = super::syntax_regions::declaration_initializer(&tokens, text, index)?;
        let projection =
            surface.project_expression(&declaration.module, text, &tokens, initializer)?;
        projection.members.member(name).cloned().or_else(|| {
            surface
                .members_of_surface_type(&declaration.module, &projection.ty)?
                .member(name)
                .cloned()
        })
    }

    /// A member reached through the receiver's inferred nominal declaration.
    ///
    /// The expression projection reads names it can resolve from the module
    /// surface. Inference adds local bindings, call results and narrowed values,
    /// and its nominal projection names the declaration identity. Reading that
    /// declaration through the same surface keeps a local `new Class()` in a
    /// callback on the class's own members.
    fn inferred_nominal_member_identity(
        &self,
        surface: &SdkSurface<'_, '_>,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        receiver_end: usize,
        name: &str,
    ) -> Option<SurfaceMember> {
        let file_id = self.snapshot.file_id_for_path(&file.path)?;
        let end = tokens.get(receiver_end)?.range.end();
        let offset = crate::text::TextPosition::new(u32::from(end).checked_sub(1)?);
        if let Some(projection) =
            surface.project_expression(file, file.document.text(), tokens, receiver_end)
            && matches!(projection.ty, SurfaceType::Union(_))
        {
            // Nominal projection flattens a union to its constituent
            // declarations. A member shared by every constituent belongs to
            // the union, but consulting the merged declaration group would
            // also answer a member only one constituent declares.
            return None;
        }
        let nominal = crate::analysis::infer::nominal_in_file(self.snapshot, file_id, offset)?;
        let crate::analysis::infer::NominalAt::Declarations(declarations) = nominal else {
            return None;
        };
        let declarations: Vec<_> = declarations
            .iter()
            .filter_map(|declaration| {
                let module = self.graph.load(&declaration.path)?;
                surface.declaration_at(&module, declaration.name_range)
            })
            .collect();
        if declarations.is_empty() {
            return None;
        }
        let members = surface.members_of_group(&declarations);
        members.member(name).cloned()
    }

    /// The language-library member named by a projected receiver.
    ///
    /// TypeScript's standard library is indexed as the SDK's ambient surface.
    /// The projection resolves project and SDK declarations, while inference
    /// already knows the receiver's primitive, array, promise, date and other
    /// built-in type. Joining those two existing facts names `Date#getDay`,
    /// `Array#length`, `Promise#then`, `String#padStart` and similar members
    /// without a second declaration model.
    fn inferred_ambient_member_identity(
        &self,
        surface: &SdkSurface<'_, '_>,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        receiver_end: usize,
        name: &str,
    ) -> Option<SurfaceMember> {
        let text = file.document.text();
        if tokens.get(receiver_end)?.kind == TokenKind::Ident {
            let receiver = token_text_for_range(text, tokens[receiver_end].range)?;
            if let Some(declaration) = surface.resolve_name_in(file, receiver)
                && let Some(member) = surface.members_of(&declaration).member(name).cloned()
            {
                return Some(member);
            }
        }
        let file_id = self.snapshot.file_id_for_path(&file.path)?;
        let end = tokens[receiver_end].range.end();
        let offset = crate::text::TextPosition::new(u32::from(end).checked_sub(1)?);
        let inferred = crate::analysis::infer::expr_type_in_file(self.snapshot, file_id, offset);
        let inferred = inferred?;
        if inferred.is_recovery {
            return None;
        }
        inferred_type_owner(&inferred.display).and_then(|owner| {
            if crate::analysis::scope::lookup_symbol(
                &file.scope,
                offset,
                &owner,
                crate::analysis::symbol::Namespace::Type,
            )
            .is_some_and(|symbol| symbol.kind == crate::analysis::symbol::SymbolKind::TypeParameter)
            {
                return None;
            }
            let declarations = surface.resolve_group_in(file, &owner);
            (!declarations.is_empty())
                .then(|| surface.members_of_group(&declarations))
                .and_then(|members| members.member(name).cloned())
        })
    }

    /// The declared constructor a construction callee names.
    ///
    /// When a class or struct has no explicit constructor this reader declines
    /// the construction callee and the historical class-name answer remains.
    pub(super) fn construction_identity(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        index: usize,
        name: &str,
    ) -> Option<(PathBuf, TextRange)> {
        let text = file.document.text();
        if !receiver_is_construction(tokens, text, index) {
            return None;
        }
        let surface = SdkSurface::with_cache(self.snapshot, &self.graph, self.sdk_modules.clone());
        let declarations = surface.constructor_signature_declarations(file, name);
        let declaration = declarations
            .iter()
            .find(|declaration| declaration.body_range.is_some())
            .or_else(|| declarations.first())?;
        Some((declaration.module.path.clone(), declaration.range))
    }

    /// The SDK declaration a custom component instance inherits its context
    /// methods from: the resolved
    /// [`COMPONENT_INSTANCE_BASE`](crate::analysis::arkui::COMPONENT_INSTANCE_BASE)
    /// class, returned only when `file`'s struct named by `name_range` is
    /// decorated as a component instance (any decorator in
    /// [`COMPONENT_STRUCT_DECORATORS`](crate::analysis::arkui::COMPONENT_STRUCT_DECORATORS))
    /// and the base resolves to an SDK-owned declaration.
    ///
    /// `None` for every other struct and for a load whose SDK does not publish
    /// the base: an instance member the SDK cannot prove stays unanswered
    /// rather than being guessed from a same-named local declaration.
    pub(super) fn component_instance_base(
        &self,
        file: &LoadedModule,
        name_range: TextRange,
    ) -> Option<(PathBuf, TextRange)> {
        let file_id = self.snapshot.file_id_for_path(&file.path)?;
        if !crate::analysis::arkui::component_instance_in_file(self.snapshot, file_id, name_range) {
            return None;
        }
        let base = self
            .graph
            .resolve_ambient(crate::analysis::arkui::COMPONENT_INSTANCE_BASE)?;
        self.is_sdk_declaration(&base.path)
            .then_some((base.path, base.name_range))
    }

    /// Whether `path` is a declaration file the **SDK** owns: everything under
    /// the model's declaration subroot. That is wider than
    /// [`is_ambient_declaration`](crate::analysis::module_graph::ModuleGraph::is_ambient_declaration),
    /// which admits only the three ambient/global areas: an SDK namespace the
    /// page imports through a kit-barrel lives in `api/@ohos.*.d.ts`, and its
    /// members are SDK declarations that need the same treatment as the
    /// ambient ones (richer hover, member-use enumeration) even though the
    /// name itself is not a global.
    pub(super) fn is_sdk_declaration(&self, path: &std::path::Path) -> bool {
        self.snapshot.sdk.owns_declaration_path(path)
            || self.snapshot.sdk.is_standard_library_path(path)
    }
}

#[cfg(all(test, debug_assertions))]
#[test]
fn a_large_same_named_arkui_surface_is_lowered_once_per_request() {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use crate::analysis::host::AnalysisHost;
    use crate::base_db::MemLoaderIo;
    use crate::features::references::references;
    use crate::project::SdkVersions;
    use crate::project::model::{ModuleModel, ProjectModel};
    use crate::resolution::sdk::SdkModel;
    use crate::text::{Document, LanguageKind, path_to_uri};
    use arkts_lsp_test_support::coords::position_of;

    const ROOT: &str = "/arkui-scale/project";
    const SDK_ROOT: &str = "/arkui-scale/sdk";
    const DECL_PATH: &str = "/arkui-scale/sdk/openharmony/ets/component/stack.d.ts";
    const PAGE_PATH: &str = "/arkui-scale/project/entry/src/main/ets/pages/Scale.ets";
    const DECL: &str = "\
declare const Stack: StackInterface;
declare interface StackInterface {
  (): StackAttribute;
}
declare class StackAttribute {}
";

    let mut page = String::from("@Component\nstruct ScalePage {\n  build() {\n");
    for index in 0..64 {
        page.push_str(&format!("    Stack() {{\n      Text('{index}')\n    }}\n"));
    }
    page.push_str("  }\n}\n");
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(DECL_PATH, DECL)
        .add_file(PAGE_PATH, page.as_str());
    let root = std::path::PathBuf::from(ROOT);
    let source_root = root.join("entry/src/main/ets");
    let project = Arc::new(ProjectModel {
        effective: Default::default(),
        root: root.clone(),
        workspace_uri: path_to_uri(&root),
        modules: vec![ModuleModel {
            name: "entry".to_string(),
            root: root.join("entry"),
            source_root,
            language: LanguageKind::ArkTs,
            dependencies: BTreeMap::new(),
            oh_modules_roots: Vec::new(),
            sdk: None,
        }],
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "arkui-component-surface-once".to_string(),
    });
    let sdk = Arc::new(SdkModel::load(
        io.as_ref(),
        std::path::PathBuf::from(SDK_ROOT),
    ));
    let page_path = std::path::PathBuf::from(PAGE_PATH);
    let page_uri = path_to_uri(&page_path);
    let mut host = AnalysisHost::with_loader_io(project, sdk, io);
    host.open(Document::from_path(
        page_uri.clone(),
        &page_path,
        1,
        page.as_str(),
    ));
    let load = host
        .try_preload_project()
        .expect("the ArkUI fixture project publishes");
    assert!(!load.report.truncated, "{:?}", load.report);
    assert!(
        load.report.failures.is_empty(),
        "{:?}",
        load.report.failures
    );
    host.load_reachable(&[std::path::PathBuf::from(DECL_PATH)]);
    let snapshot = host.snapshot();
    let position = position_of(&page, "Stack", 40);

    let (locations, first) =
        super::measure_navigation_work(|| references(&snapshot, &page_uri, position, true));
    assert_eq!(first.arkui_component_surface_files, 1);
    assert!(
        locations.len() >= 64,
        "every same-named component call is an occurrence: {}",
        locations.len()
    );

    let (again, second) =
        super::measure_navigation_work(|| references(&snapshot, &page_uri, position, true));
    assert_eq!(again, locations);
    assert_eq!(
        second.arkui_component_surface_files, 0,
        "the second request reuses the completed ArkUI surface module"
    );
}
