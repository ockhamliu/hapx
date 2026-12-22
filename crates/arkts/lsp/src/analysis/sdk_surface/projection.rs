//! The **expression type projection**: one token-driven walk that turns a
//! receiver expression (`Text('x').id('a')`) into the declared type and member
//! identity behind it, over the same declaration surface completion, signature
//! help and hover read.
//!
//! # Why this exists
//!
//! Before this module the ArkUI attribute chain was resolved by two name-keyed
//! guesses in the navigation layer: `resolve_ambient_attribute` spelled
//! `<Component>Attribute` from the component name, and the SDK member reader
//! took only the *immediate* callee (`Text('x').id('a').fontSize` read `id` as
//! the component and found no `IdAttribute`). Both are replaced here by one
//! semantic walk: every step projects the **declared type** of the step before
//! it.
//!
//! ```text
//! Text(...)              -> TextInterface's call signature result -> TextAttribute
//! Text(...).id(...)      -> TextAttribute's member `id` (inherited from
//!                           CommonMethod<TextAttribute> with `T` substituted)
//!                        -> that member's call signature result -> TextAttribute
//! ...fontSize(...)       -> TextAttribute's own member `fontSize`
//! ```
//!
//! The walk reads only declarations: no component, attribute or enum name is
//! spelled here, and the `<Name>Attribute` convention is gone. The generic
//! `CommonMethod<T>` heritage is traversed by [`SdkSurface::members_of_surface_type`],
//! so an inherited member carries its substituted signature.
//!
//! # Supported shapes
//!
//! A receiver expression is read from its **last token** backwards:
//!
//! * a bare identifier (or a dotted chain of members): `Text`, `hilog`,
//!   `ohos.ability`;
//! * a call `callee(args)`, whose result is the callee's first declared call
//!   signature's return type;
//! * a property access `receiver.member`, whose result is that member's
//!   declared type;
//! * an element access `receiver[index]`, whose result is the receiver's array
//!   element type;
//! * a parenthesized expression `(expr)` (a single expression; a top-level
//!   binary inside degrades rather than guessing);
//! * an ArkUI trailing body `Component() { … }.member`, whose block is skipped
//!   and whose receiver is the component call before it.
//!
//! Everything else — a reserved word other than `this`, an unresolved head, a
//! member no declaration carries, a type the reader cannot model — returns
//! `None` (fail closed) or an explicitly degraded [`ExpressionType`]. A caller
//! must never invent a declaration this walk did not name.
//!
//! `this` is a supported head only where the language gives it a declaration
//! identity: inside a struct decorated as a custom component instance it
//! carries the SDK component base's members (see
//! [`crate::analysis::arkui::COMPONENT_INSTANCE_BASE`]); anywhere else it
//! stays unanswered.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use crate::analysis::arkui::arkui_hir_in_file;
use crate::analysis::module_graph::LoadedModule;
use crate::analysis::receiver::CallResult;
use crate::analysis::scope::lookup_symbol;
use crate::analysis::symbol::Namespace;
use crate::analysis::symbol::SymbolKind;
use crate::syntax::green::{GreenElement, GreenNode};
use crate::syntax::kind::SyntaxKind;
use crate::syntax::tree::children_with_ranges;
use crate::syntax::{Token, TokenKind};
use crate::text::{TextPosition, TextRange};

use super::SdkSurface;
use super::model::{
    Degradation, MemberSurface, SignatureSurface, SurfaceDecl, SurfaceMember, SurfaceParameter,
    SurfaceSignature, SurfaceType,
};
use super::type_parser::{base_bindings, read_surface_type, render_surface_type, substitute_type};

/// The projected type of one receiver expression, plus the declaration the
/// expression itself named.
#[derive(Clone, Debug)]
pub struct ExpressionType {
    /// The declaration the expression **itself** names: a head identifier's
    /// declaration group's canonical site, or the member of a property access.
    /// `None` for a call result, an element access and a parenthesized
    /// expression, which name no declaration of their own.
    pub declaration: Option<SurfaceDecl>,
    /// The value's call signatures, when it is callable.
    pub call_signatures: Option<SignatureSurface>,
    /// The members of the expression's type.
    pub members: MemberSurface,
    /// The expression's type, read structurally.
    pub ty: SurfaceType,
    /// Whether the whole walk was read from declarations without a bound or an
    /// unmodelled type.
    pub complete: bool,
    /// Every reason the walk is not complete, in traversal order.
    pub degraded: Vec<Degradation>,
}

impl ExpressionType {
    /// The call signatures of the member `name` of this projected type: the
    /// declared overloads, or a synthesized signature for a property whose type
    /// is a function type. `None` when the type declares no such callable.
    pub fn member_call_signatures(&self, name: &str) -> Option<SignatureSurface> {
        member_signatures(self.members.member(name)?)
    }
}

/// Request-internal projection representation. Public callers keep the owned
/// ExpressionType contract; intermediate chain steps share the same immutable
/// member face and only materialize it at that boundary.
struct Projection {
    declaration: Option<SurfaceDecl>,
    call_signatures: Option<SignatureSurface>,
    members: Rc<MemberSurface>,
    ty: SurfaceType,
    complete: bool,
    degraded: Vec<Degradation>,
}

impl Projection {
    fn into_owned(self) -> ExpressionType {
        ExpressionType {
            declaration: self.declaration,
            call_signatures: self.call_signatures,
            members: (*self.members).clone(),
            ty: self.ty,
            complete: self.complete,
            degraded: self.degraded,
        }
    }
}

impl SdkSurface<'_, '_> {
    /// Project the type of the receiver expression whose last token is
    /// `tokens[end]`.
    ///
    /// `text` is the source text `tokens` were lexed from, so a token's spelling
    /// is read without a second lex. `None` for a token that ends no expression
    /// this walk models, for a name the surface does not declare, and for a
    /// chain whose head is not an SDK or project declaration.
    pub fn project_expression(
        &self,
        module: &Arc<LoadedModule>,
        text: &str,
        tokens: &[Token],
        end: usize,
    ) -> Option<ExpressionType> {
        self.project(module, text, tokens, end, 0)
            .map(Projection::into_owned)
    }

    /// The member `member` of the type projected at `tokens[receiver_end]`.
    /// `None` when the receiver does not project or declares no such member —
    /// the honest "this chain names no declaration" answer.
    pub fn member_of_expression(
        &self,
        module: &Arc<LoadedModule>,
        text: &str,
        tokens: &[Token],
        receiver_end: usize,
        member: &str,
    ) -> Option<SurfaceMember> {
        self.project(module, text, tokens, receiver_end, 0)?
            .members
            .member(member)
            .cloned()
    }

    /// The member `member` of an unannotated callback parameter declared at
    /// `parameter_index`.
    ///
    /// Callback parameters receive their type from the signature at the call
    /// site. The argument's declared callable type is resolved in the SDK
    /// module that wrote it, its generic arguments are substituted, and the
    /// parameter at the callback's own position names the projected type.
    pub(crate) fn contextual_parameter_member(
        &self,
        module: &Arc<LoadedModule>,
        text: &str,
        tokens: &[Token],
        parameter_index: usize,
        member: &str,
    ) -> Option<SurfaceMember> {
        let callback = enclosing_callback(tokens, parameter_index)?;
        let callee_end = callback.call_open.checked_sub(1)?;
        let callee = self.project(module, text, tokens, callee_end, 1)?;
        let declaration = callee.declaration.as_ref()?;
        let signatures = callee.call_signatures.as_ref()?;
        let argument_count = call_argument_count(tokens, callback.call_open, callback.call_close)?;
        let mut parameter_types: Vec<(Arc<LoadedModule>, SurfaceType)> = Vec::new();
        for signature in signatures
            .signatures
            .iter()
            .filter(|signature| !signature.has_body)
            .filter(|signature| signature_accepts_arity(signature, argument_count))
        {
            let Some(argument) = signature.parameters.get(callback.argument) else {
                continue;
            };
            let Some((written_in, ty)) =
                self.callback_parameter_type(&declaration.module, &argument.ty, callback.parameter)
            else {
                continue;
            };
            if !parameter_types
                .iter()
                .any(|(held_scope, held_ty)| held_scope.path == written_in.path && held_ty == &ty)
            {
                parameter_types.push((written_in, ty));
            }
        }
        let [(written_in, ty)] = parameter_types.as_slice() else {
            return None;
        };
        self.members_of_surface_type(module, ty)
            .or_else(|| self.members_of_surface_type(written_in, ty))
            .or_else(|| self.members_of_surface_type(&declaration.module, ty))
            .and_then(|surface| surface.member(member).cloned())
    }

    fn callback_parameter_type(
        &self,
        written_in: &Arc<LoadedModule>,
        ty: &SurfaceType,
        parameter: usize,
    ) -> Option<(Arc<LoadedModule>, SurfaceType)> {
        match ty {
            SurfaceType::Function { parameters, .. } => {
                Some((written_in.clone(), parameters.get(parameter)?.clone()))
            }
            SurfaceType::Union(constituents) => constituents
                .iter()
                .filter(|constituent| !matches!(constituent, SurfaceType::Name { path, .. } if path.as_slice() == ["undefined"]))
                .find_map(|constituent| {
                    self.callback_parameter_type(written_in, constituent, parameter)
                }),
            SurfaceType::Name { path, args } => {
                let declarations = self.resolve_group_in(written_in, &path.join("."));
                let parameters = declarations
                    .iter()
                    .map(|declaration| self.decl_type_parameters(declaration))
                    .find(|parameters| !parameters.is_empty())
                    .unwrap_or_default()
                    .into_iter()
                    .map(String::from)
                    .collect::<Vec<_>>();
                let bindings = parameters
                    .iter()
                    .zip(args)
                    .map(|(parameter, argument)| (parameter.clone(), argument.clone()))
                    .collect::<HashMap<_, _>>();
                let mut found: Vec<(Arc<LoadedModule>, SurfaceType)> = Vec::new();
                for declaration in declarations {
                    let (ty, scope) = if declaration.kind == crate::syntax::ItemKind::TypeAlias {
                        let (ty, scope) = self.scoped_alias_type(&declaration);
                        (ty, scope)
                    } else {
                        let signatures = self.call_signatures_of_group(std::slice::from_ref(
                            &declaration,
                        ))?;
                        let signature = signatures.signatures.first()?;
                        let ty = SurfaceType::Function {
                            parameters: signature
                                .parameters
                                .iter()
                                .map(|parameter| parameter.ty.clone())
                                .collect(),
                            ret: Box::new(signature.ret.clone()),
                        };
                        (ty, declaration.module.clone())
                    };
                    let ty = super::type_parser::substitute_type(&ty, &bindings);
                    let resolved = self.callback_parameter_type(&scope, &ty, parameter)?;
                    if !found
                        .iter()
                        .any(|(held_scope, held_ty)| {
                            held_scope.path == resolved.0.path && held_ty == &resolved.1
                        })
                    {
                        found.push(resolved);
                    }
                }
                let [resolved] = found.as_slice() else {
                    return None;
                };
                Some(resolved.clone())
            }
            _ => None,
        }
    }

    /// The declaration of a local `@Extend` or `@Styles` call at `callee`.
    ///
    /// An `@Extend` declaration answers only when its declared component base
    /// is the receiver's projected type. `@Styles` declarations remain
    /// applicable to component receivers without a written base. The returned
    /// declaration is the project function token, so Definition and Hover read
    /// the same local declaration that makes the chain step valid.
    pub(crate) fn local_attribute_call_declaration(
        &self,
        module: &Arc<LoadedModule>,
        text: &str,
        tokens: &[Token],
        callee: usize,
    ) -> Option<SurfaceDecl> {
        let (kind, range) =
            self.local_implicit_attribute_definition(module, text, tokens, callee)?;
        if matches!(kind, LocalImplicitAttributeCall::Extend) {
            let receiver_end = callee.checked_sub(2)?;
            if !self.transparent_extend_receiver(module, text, tokens, callee, receiver_end, 0) {
                return None;
            }
        }
        self.declaration_at(module, range)
    }

    /// The member and call signatures of an ArkUI implicit attribute receiver:
    /// the component named by `@Extend(Component)` or the generic
    /// `CommonAttribute` used by `@Styles`.
    ///
    /// Ordinary member access projects its receiver expression. These decorator
    /// bodies deliberately begin with `.attribute(…)` and have no expression to
    /// project, so the HIR supplies the omitted base.
    pub(crate) fn implicit_attribute_signatures(
        &self,
        module: &Arc<LoadedModule>,
        base: &str,
        member: &str,
    ) -> Option<(SurfaceDecl, SignatureSurface)> {
        let member = self.implicit_attribute_member(module, base, member)?;
        let signatures = member_signatures(&member)?;
        Some((member.declaration, signatures))
    }

    /// The full SDK member reached through an omitted `@Extend`/`@Styles`
    /// receiver. Hover and definition need the same member identity and
    /// documentation as an explicit chain.
    pub(crate) fn implicit_attribute_member(
        &self,
        module: &Arc<LoadedModule>,
        base: &str,
        member: &str,
    ) -> Option<SurfaceMember> {
        let value = self.named_value(module, base)?;
        let receiver = if value.call_signatures.is_some() {
            self.call_result(module, &value)?
        } else {
            value
        };
        receiver.members.member(member).cloned()
    }

    /// Whether the value the receiver expression ending at `tokens[receiver_end]`
    /// hands out is a **wrapper** — its callee's `async` promise, an explicit
    /// `Promise<T>`, a `T[]`/tuple annotation — rather than the type that
    /// callee declares.
    ///
    /// This is the one question a consumer asks when its own receiver walk would
    /// otherwise fall back to something *name-keyed*: a member it found by name
    /// is a member of the **inner** type body, not of the wrapper the call
    /// actually produced, so the consumer refuses it rather than contradicting
    /// the navigation identity axis, which reads the same conclusion through
    /// [`crate::analysis::receiver`]. It is `false` for a receiver that merely
    /// fails to project — an unmodelled receiver is that consumer's own business,
    /// and this surface never refuses one on its behalf.
    pub fn expression_wraps_its_result(
        &self,
        module: &Arc<LoadedModule>,
        text: &str,
        tokens: &[Token],
        receiver_end: usize,
    ) -> bool {
        self.project(module, text, tokens, receiver_end, 0)
            .is_some_and(|expression| expression.degraded.contains(&Degradation::WrappedResult))
    }

    /// The walk. `depth` bounds the recursion (a pathological parenthesized
    /// nest must not recurse without bound).
    fn project(
        &self,
        module: &Arc<LoadedModule>,
        text: &str,
        tokens: &[Token],
        end: usize,
        depth: usize,
    ) -> Option<Projection> {
        if depth > MAX_PROJECTION_DEPTH {
            return None;
        }
        let token = tokens.get(end)?;
        match token.kind {
            // An ArkUI trailing body: `Component() { … }` is the component call
            // before the block. A body is not a value of its own.
            TokenKind::RBrace => {
                let open = matching_open(tokens, end)?;
                self.project(module, text, tokens, open.checked_sub(1)?, depth + 1)
            }
            TokenKind::RParen => {
                let open = matching_open(tokens, end)?;
                let callee_end = callee_end_before_arguments(tokens, open);
                match callee_end.map(|prev| tokens[prev].kind) {
                    // A call: the token before `(` ends the callee expression.
                    Some(
                        TokenKind::Ident
                        | TokenKind::RParen
                        | TokenKind::RBracket
                        | TokenKind::RBrace
                        | TokenKind::QuestionDot,
                    ) => {
                        if let Some(kind) =
                            self.local_implicit_attribute_call(module, tokens, open - 1)
                        {
                            match kind {
                                LocalImplicitAttributeCall::Extend => {
                                    let receiver_end = open.checked_sub(3)?;
                                    if self.transparent_extend_receiver(
                                        module,
                                        text,
                                        tokens,
                                        open - 1,
                                        receiver_end,
                                        depth + 1,
                                    ) {
                                        return self.project(
                                            module,
                                            text,
                                            tokens,
                                            receiver_end,
                                            depth + 1,
                                        );
                                    }
                                }
                                LocalImplicitAttributeCall::Styles => {
                                    let receiver_end = open.checked_sub(3)?;
                                    return self.project(
                                        module,
                                        text,
                                        tokens,
                                        receiver_end,
                                        depth + 1,
                                    );
                                }
                            }
                        }
                        let callee_end = callee_end?;
                        let construction = construction_callee(tokens, text, callee_end);
                        let callee = self.project(module, text, tokens, callee_end, depth + 1);
                        if construction {
                            if let Some(result) = self.construction_result(
                                module,
                                text,
                                tokens,
                                callee_end,
                                open,
                                callee.as_ref(),
                            ) {
                                return Some(result);
                            }
                            return callee;
                        }
                        let mut callee = callee?;
                        if callee_end + 1 < open
                            && let Some(signature) =
                                callee.call_signatures.as_mut().and_then(|surface| {
                                    match surface.signatures.as_mut_slice() {
                                        [signature] => Some(signature),
                                        _ => None,
                                    }
                                })
                            && let Some(written) = text.get(
                                usize::from(tokens[callee_end].range.start())
                                    ..usize::from(tokens[open - 1].range.end()),
                            )
                        {
                            let unbound =
                                enclosing_type_parameters(&module.scope, token.range.start());
                            let written = read_surface_type(written, &unbound);
                            let bindings = base_bindings(
                                &written,
                                &signature.type_parameters,
                                &HashMap::new(),
                            );
                            signature.ret = substitute_type(&signature.ret, &bindings);
                        }
                        self.call_result(module, &callee)
                    }
                    // A parenthesized sequence takes the value of its final operand.
                    _ => {
                        let inner = end.checked_sub(1)?;
                        if inner <= open {
                            return None;
                        }
                        if contains_top_level_operator(tokens, open + 1, end) {
                            let file = self.snapshot.file_id_for_path(&module.path)?;
                            let parsed = self.snapshot.parse_id(file)?;
                            let range =
                                TextRange::new(tokens[open].range.start(), token.range.end());
                            let (group, start) =
                                initializer_expression_node(&parsed.output.green, range)?;
                            let (sequence, start) =
                                direct_expression_children(&group, start).pop()?;
                            if sequence.kind() != SyntaxKind::SequenceExpression {
                                return None;
                            }
                            let (last, start) =
                                direct_expression_children(&sequence, start).pop()?;
                            let last_end = start + last.text_len();
                            let index = tokens[..end]
                                .binary_search_by_key(&last_end, |token| token.range.end())
                                .ok()?;
                            return self.project(module, text, tokens, index, depth + 1);
                        }
                        self.project(module, text, tokens, inner, depth + 1)
                    }
                }
            }
            TokenKind::RBracket => {
                let open = matching_open(tokens, end)?;
                let object_end = open.checked_sub(1)?;
                let object = self.project(module, text, tokens, object_end, depth + 1)?;
                // An element access continues into the array's element type.
                let element = array_element_type(&object.ty)?;
                let written_in = object
                    .declaration
                    .as_ref()
                    .map_or_else(|| module.clone(), |declaration| declaration.module.clone());
                let (element, folded_in) = match self.expand_alias_type(&written_in, &element) {
                    Some((expanded, scope)) => (expanded, scope),
                    None => (element, module.clone()),
                };
                let members = self
                    .members_of_surface_type(&folded_in, &element)
                    .or_else(|| {
                        let SurfaceType::Name { path, .. } = &element else {
                            return None;
                        };
                        let declarations = self.resolve_group_in(module, &path.join("."));
                        (!declarations.is_empty())
                            .then(|| Rc::new(self.members_of_group(&declarations)))
                    })?;
                let complete = object.complete && members.complete;
                Some(Projection {
                    declaration: None,
                    call_signatures: None,
                    members,
                    ty: element,
                    complete,
                    degraded: object.degraded,
                })
            }
            TokenKind::Ident => {
                let name = token_text(text, token)?;
                if let Some(dot) = end.checked_sub(1)
                    && matches!(tokens[dot].kind, TokenKind::Dot | TokenKind::QuestionDot)
                {
                    let receiver_end = dot.checked_sub(1)?;
                    let receiver = self.project(module, text, tokens, receiver_end, depth + 1)?;
                    let member = receiver.members.member(name)?.clone();
                    let mut degraded = receiver.degraded;
                    merge_degraded(&mut degraded, &receiver.members.degraded);
                    // A member whose declared type is a `type` alias denotes the
                    // aliased type: the next step reads that type's
                    // face and the projected `ty` is the expanded expression, so
                    // the operator gate sees a union/intersection the alias
                    // wrote exactly as it sees one written inline.
                    let written_in = member.declaration.module.clone();
                    let (ty, folded_in, alias_read) =
                        match self.expand_alias_type(&written_in, &member.ty) {
                            Some((expanded, scope)) => (expanded, scope, true),
                            None => (member.ty.clone(), module.clone(), false),
                        };
                    let members = match self.members_of_surface_type(&folded_in, &ty) {
                        Some(surface) => surface,
                        None if !alias_read => self
                            .members_of_surface_type(&written_in, &ty)
                            .unwrap_or_else(empty_surface),
                        None if alias_read => unresolved_surface(Degradation::UnresolvedType),
                        None => empty_surface(),
                    };
                    merge_degraded(&mut degraded, &members.degraded);
                    let complete = receiver.complete && members.complete && degraded.is_empty();
                    Some(Projection {
                        declaration: Some(member.declaration.clone()),
                        call_signatures: member_signatures(&member),
                        members,
                        ty,
                        complete,
                        degraded,
                    })
                } else if crate::analysis::arkui::is_this_receiver(name) {
                    self.component_instance(module, token)
                } else {
                    self.named_value_at(module, text, tokens, end, name, depth)
                        .or_else(|| {
                            if depth > MAX_MEMBER_CHAIN_DEPTH {
                                return None;
                            }
                            lookup_symbol(
                                &module.scope,
                                token.range.start(),
                                name,
                                Namespace::Value,
                            )
                            .filter(|symbol| {
                                !module.scope.symbols.iter().any(|module_symbol| {
                                    module_symbol.name_range == symbol.name_range
                                })
                            })
                            .and_then(|symbol| {
                                self.local_value(module, text, tokens, token, symbol)
                            })
                        })
                        .or_else(|| self.named_value(module, name))
                }
            }
            _ => None,
        }
    }

    /// The instance a construction names, including explicit type arguments
    /// (`new Map<string, SampleItem>()`). A class value and a constructor
    /// interface such as `MapConstructor` both resolve through the constructed
    /// type's own member surface.
    fn construction_result(
        &self,
        module: &Arc<LoadedModule>,
        text: &str,
        tokens: &[Token],
        callee_end: usize,
        arguments_open: usize,
        callee: Option<&Projection>,
    ) -> Option<Projection> {
        let start = qualified_name_start(tokens, callee_end)?;
        let generic_end = arguments_open.checked_sub(1)?;
        let written = text.get(
            usize::from(tokens.get(start)?.range.start())
                ..usize::from(tokens.get(generic_end)?.range.end()),
        )?;
        let ty = read_surface_type(written, &HashSet::new());
        if matches!(ty, SurfaceType::Missing | SurfaceType::Opaque(_)) {
            return None;
        }
        let members = self.members_of_surface_type(module, &ty)?;
        let mut degraded = callee.map_or_else(Vec::new, |callee| callee.degraded.clone());
        merge_degraded(&mut degraded, &members.degraded);
        Some(Projection {
            declaration: callee.and_then(|callee| callee.declaration.clone()),
            call_signatures: None,
            members,
            ty,
            complete: callee.is_none_or(|callee| callee.complete) && degraded.is_empty(),
            degraded,
        })
    }

    /// A lexical value's inferred type and member surface.
    ///
    /// Module declarations and imports keep [`Self::named_value`], whose
    /// declaration identity and call signatures are available from the module
    /// graph. Parameters and nested bindings have no [`SurfaceDecl`], but the
    /// shared inference facade names the type their use carries. That type is
    /// read in the module where its annotation was written, so the following
    /// member step resolves the same SDK or ambient declaration as an
    /// expression using a module-level value.
    fn local_value(
        &self,
        module: &Arc<LoadedModule>,
        text: &str,
        tokens: &[Token],
        token: &Token,
        symbol: &crate::analysis::symbol::Symbol,
    ) -> Option<Projection> {
        let file = self.snapshot.file_id_for_path(&module.path)?;
        let ty = self
            .written_local_type(module, text, tokens, symbol)
            .or_else(|| {
                crate::analysis::infer::surface_type_in_file(
                    self.snapshot,
                    file,
                    token.range.start(),
                )
            })?;
        let (ty, members) = self
            .members_of_surface_type(module, &ty)
            .map(|members| (ty.clone(), members))
            .or_else(|| {
                let void = builtin_member_receiver(&ty)?;
                self.members_of_surface_type(module, &void)
                    .map(|members| (void, members))
            })?;
        let complete = members.complete;
        let degraded = members.degraded.clone();
        Some(Projection {
            declaration: None,
            call_signatures: None,
            members,
            ty,
            complete,
            degraded,
        })
    }

    /// The type a lexical declaration writes.
    ///
    /// Inference can lose the namespace segments of a qualified annotation or
    /// fail to lower an enclosing component body. The declaration's own
    /// annotation remains the source fact, so it is read first with the binder's
    /// enclosing type parameters; inference remains the fallback for an
    /// unannotated local.
    fn written_local_type(
        &self,
        module: &Arc<LoadedModule>,
        text: &str,
        tokens: &[Token],
        symbol: &crate::analysis::symbol::Symbol,
    ) -> Option<super::SurfaceType> {
        let declaration_tokens: Vec<Token> = tokens
            .iter()
            .filter(|token| token.range.start() >= symbol.range.start())
            .filter(|token| token.range.end() <= symbol.range.end())
            .cloned()
            .collect();
        let colon = declaration_tokens
            .iter()
            .position(|token| token.kind == TokenKind::Colon)?;
        let mut depth = 0u32;
        let stop = declaration_tokens
            .iter()
            .enumerate()
            .skip(colon + 1)
            .find_map(|(index, token)| {
                match token.kind {
                    TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace | TokenKind::Lt => {
                        depth += 1
                    }
                    TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace | TokenKind::Gt => {
                        depth = depth.saturating_sub(1)
                    }
                    TokenKind::Eq if depth == 0 => return Some(index),
                    _ => {}
                }
                None
            })
            .unwrap_or(declaration_tokens.len());
        let first = declaration_tokens.get(colon + 1)?;
        let last = declaration_tokens.get(stop.checked_sub(1)?)?;
        let annotation = text
            .get(u32::from(first.range.start()) as usize..u32::from(last.range.end()) as usize)?;
        let unbound = enclosing_type_parameters(&module.scope, symbol.range.start());
        let ty = super::type_parser::read_surface_type(annotation, &unbound);
        (!matches!(
            ty,
            super::SurfaceType::Missing | super::SurfaceType::Opaque(_)
        ))
        .then_some(ty)
    }

    /// The projection of `this` inside a custom component instance.
    ///
    /// `@Component`/`@ComponentV2`/`@CustomDialog` structs compile to instances
    /// of the SDK's [`COMPONENT_INSTANCE_BASE`](crate::analysis::arkui::COMPONENT_INSTANCE_BASE),
    /// so `this` carries that class's instance members — `getUIContext()` and
    /// everything its result reaches. The enclosing struct is located
    /// syntactically and only the SDK base is read: a `this` in any other body
    /// (a plain struct, a class, a nested function) answers nothing rather than
    /// borrowing the base's members, and a load whose SDK does not publish the
    /// base answers nothing rather than guessing.
    fn component_instance(&self, module: &Arc<LoadedModule>, token: &Token) -> Option<Projection> {
        let file = self.snapshot.file_id_for_path(&module.path)?;
        let parsed = self.snapshot.parse_id(file)?;
        let struct_name_range =
            enclosing_component_struct(&parsed.output.module.items, token.range.start())?;
        let base = self
            .graph
            .resolve_ambient(crate::analysis::arkui::COMPONENT_INSTANCE_BASE)?;
        let declaration = self.declaration_at(&base.file, base.name_range)?;
        let name = base.name?;
        // The instance carries the SDK base's members *and* the struct's own:
        // a chain that starts at a declared field (`this.pageRouter.pushUrl(…)`)
        // reads the field's declared type, then continues on the SDK type it
        // names. Own members come first so they win a same-named base member.
        let base_members = self.members_of(&declaration);
        let own_members = self
            .declaration_at(module, struct_name_range)
            .map(|own| self.members_of(&own));
        let has_index_signature = base_members.has_index_signature
            || own_members
                .as_ref()
                .is_some_and(|own| own.has_index_signature);
        let allows_unlisted_keys = base_members.allows_unlisted_keys
            || own_members
                .as_ref()
                .is_some_and(|own| own.allows_unlisted_keys);
        let mut members = own_members
            .as_ref()
            .map(|own| own.members.clone())
            .unwrap_or_default();
        members.extend(base_members.members.iter().cloned());
        let mut degraded = base_members.degraded.clone();
        let mut complete = base_members.complete;
        if let Some(own) = own_members {
            complete &= own.complete;
            degraded.extend(own.degraded);
        }
        Some(Projection {
            declaration: None,
            call_signatures: None,
            members: Rc::new(MemberSurface {
                members,
                has_index_signature,
                allows_unlisted_keys,
                complete,
                degraded: degraded.clone(),
            }),
            ty: SurfaceType::Name {
                path: vec![name],
                args: Vec::new(),
            },
            complete,
            degraded,
        })
    }

    /// The projection of a bare (possibly dotted) name in `module`: the
    /// declaration group it resolves to, its call signatures, the members of
    /// its type, and the type itself.
    fn named_value(&self, module: &Arc<LoadedModule>, name: &str) -> Option<Projection> {
        let declarations = self.resolve_group_in(module, name);
        let value_declarations: Vec<_> = declarations
            .iter()
            .filter(|declaration| {
                crate::analysis::item_tree::SymbolSpaces::for_kind(declaration.kind)
                    .contains(crate::analysis::item_tree::SymbolSpaces::VALUE)
            })
            .cloned()
            .collect();
        let declarations = if value_declarations.is_empty() {
            declarations
        } else {
            value_declarations
        };
        let declaration = declarations.first().cloned()?;
        let value_written_in_declaring_module = declaration.name.is_none();
        let call_signatures = self.call_signatures_of_group(&declarations);
        let mut degraded: Vec<Degradation> = Vec::new();
        if let Some(surface) = &call_signatures {
            merge_degraded(&mut degraded, &surface.degraded);
        }
        let ty = self.value_type(&declaration);
        // A value whose annotation is a `type` alias denotes the aliased type
        // read in the declaration's own file because that is where
        // the annotation's names mean what they mean.
        let (ty, folded_in, alias_read) = match self.expand_alias_type(&declaration.module, &ty) {
            Some((expanded, scope)) => (expanded, scope, true),
            None if value_written_in_declaring_module => (ty, declaration.module.clone(), false),
            None => (ty, module.clone(), false),
        };
        // The members of a bare name are the members of the **type** it denotes
        // (`const Text: TextInterface`), and — when that type has none — the
        // declaration group's own members, which is where a merged
        // `function Util` + `namespace Util` keeps its children.
        let members = match self.members_of_surface_type(&folded_in, &ty) {
            Some(surface) if !surface.members.is_empty() => surface,
            Some(surface) => {
                let group = self.members_of_group(&declarations);
                if group.members.is_empty() {
                    surface
                } else {
                    Rc::new(group)
                }
            }
            None if alias_read => unresolved_surface(Degradation::UnresolvedType),
            None => self
                .members_of_surface_type(&declaration.module, &ty)
                .unwrap_or_else(|| Rc::new(self.members_of_group(&declarations))),
        };
        merge_degraded(&mut degraded, &members.degraded);
        let complete = members.complete && degraded.is_empty();
        Some(Projection {
            declaration: Some(declaration),
            call_signatures,
            members,
            ty,
            complete,
            degraded,
        })
    }

    /// A function-local binding uses the type written on its declaration.
    /// Module declarations and imports keep [`Self::named_value`]'s existing
    /// resolution. An unannotated binding is left to inference and the
    /// initializer readers rather than guessed from its spelling.
    fn named_value_at(
        &self,
        module: &Arc<LoadedModule>,
        text: &str,
        tokens: &[Token],
        end: usize,
        name: &str,
        depth: usize,
    ) -> Option<Projection> {
        if depth > MAX_MEMBER_CHAIN_DEPTH {
            return None;
        }
        let token = tokens.get(end)?;
        let symbol = lookup_symbol(
            &module.scope,
            token.range.start(),
            name,
            module.namespaces.namespace_at(token.range.start()),
        )?;
        if !matches!(
            symbol.kind,
            SymbolKind::Parameter
                | SymbolKind::Const
                | SymbolKind::Let
                | SymbolKind::Var
                | SymbolKind::Field
        ) {
            return None;
        }
        let declaration = tokens
            .iter()
            .position(|candidate| candidate.range == symbol.name_range)?;
        let mut cursor = declaration + 1;
        while matches!(
            tokens.get(cursor).map(|token| token.kind),
            Some(TokenKind::Question | TokenKind::Exclamation)
        ) {
            cursor += 1;
        }
        if tokens.get(cursor)?.kind == TokenKind::Eq {
            let start = cursor + 1;
            let finish = declaration_initializer_end(text, tokens, start)?;
            let construction = token_text(text, tokens.get(start)?) == Some("new");
            if !construction
                && initializer_is_callable(self.snapshot, &module.path, tokens, start, finish)
            {
                return None;
            }
            let projected = self.project(module, text, tokens, finish, depth + 1);
            if truthy_guard_excludes_nullish(text, tokens, end, name)
                && let Some(value) = projected.as_ref()
                && let Some(ty) = without_nullish(&value.ty)
                && let Some(members) = self.members_of_surface_type(module, &ty)
            {
                let mut degraded = value.degraded.clone();
                merge_degraded(&mut degraded, &members.degraded);
                return Some(Projection {
                    declaration: value.declaration.clone(),
                    call_signatures: value.call_signatures.clone(),
                    members,
                    ty,
                    complete: value.complete && degraded.is_empty(),
                    degraded,
                });
            }
            if projected
                .as_ref()
                .is_some_and(|value| value.complete && !value.members.members.is_empty())
            {
                return projected;
            }
            let local = self.local_value(module, text, tokens, token, symbol);
            return local.or(projected);
        }
        if tokens.get(cursor)?.kind != TokenKind::Colon {
            return None;
        }
        let start = cursor + 1;
        let mut depth = 0usize;
        let finish = tokens
            .iter()
            .enumerate()
            .skip(start)
            .find_map(|(index, token)| {
                match token.kind {
                    TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace | TokenKind::Lt => {
                        depth += 1
                    }
                    TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace | TokenKind::Gt
                        if depth > 0 =>
                    {
                        depth -= 1;
                    }
                    TokenKind::Eq | TokenKind::Semi | TokenKind::Comma | TokenKind::RParen
                        if depth == 0 =>
                    {
                        return Some(index);
                    }
                    _ => {}
                }
                None
            })
            .unwrap_or(tokens.len());
        let start = usize::from(tokens.get(start)?.range.start());
        let end = usize::from(tokens.get(finish.checked_sub(1)?)?.range.end());
        let written = text.get(start..end)?;
        let unbound = enclosing_type_parameters(&module.scope, symbol.range.start());
        let ty = read_surface_type(written, &unbound);
        let (ty, written_in) = match self.expand_alias_type(module, &ty) {
            Some((expanded, scope)) => (expanded, scope),
            None => (ty, module.clone()),
        };
        let members = self.members_of_surface_type(&written_in, &ty)?;
        let complete = members.complete;
        let degraded = members.degraded.clone();
        Some(Projection {
            declaration: None,
            call_signatures: None,
            members,
            ty,
            complete,
            degraded,
        })
    }

    /// Resolve the implicit receiver named by `@Extend(Component)` or the
    /// generic base shared by `@Styles`. A call to a local decorator function is
    /// transparent in an attribute chain, so the following SDK attribute must
    /// continue from that receiver instead of stopping at the project function.
    fn local_implicit_attribute_call(
        &self,
        module: &Arc<LoadedModule>,
        tokens: &[Token],
        callee: usize,
    ) -> Option<LocalImplicitAttributeCall> {
        self.local_implicit_attribute_definition(module, module.document.text(), tokens, callee)
            .map(|(kind, _)| kind)
    }

    fn local_implicit_attribute_definition(
        &self,
        module: &Arc<LoadedModule>,
        text: &str,
        tokens: &[Token],
        callee: usize,
    ) -> Option<(LocalImplicitAttributeCall, TextRange)> {
        let token = tokens.get(callee)?;
        if token.kind != TokenKind::Ident
            || !matches!(
                tokens.get(callee.checked_sub(1)?)?.kind,
                TokenKind::Dot | TokenKind::QuestionDot
            )
        {
            return None;
        }
        let name = token_text(text, token)?;
        let symbol = lookup_symbol(
            &module.scope,
            token.range.start(),
            name,
            module.namespaces.namespace_at(token.range.start()),
        )?;
        if symbol.kind != SymbolKind::Function
            || !symbol
                .decorators
                .iter()
                .any(|name| matches!(name.as_str(), "Extend" | "AnimatableExtend" | "Styles"))
        {
            return None;
        }
        let file_id = self.snapshot.file_id_for_path(&module.path)?;
        let hir = arkui_hir_in_file(self.snapshot, file_id)?;
        let owner = enclosing_container_name(&module.scope, token.range.start());

        let global: Vec<_> = hir
            .styles_defs
            .iter()
            .filter(|definition| {
                definition.owner.is_none() && definition.name.as_deref() == Some(name)
            })
            .map(|definition| (LocalImplicitAttributeCall::Styles, definition.name_range))
            .chain(
                hir.extend_defs
                    .iter()
                    .filter(|definition| {
                        definition.owner.is_none() && definition.name.as_deref() == Some(name)
                    })
                    .map(|definition| (LocalImplicitAttributeCall::Extend, definition.name_range)),
            )
            .collect();
        match global.as_slice() {
            [] => {}
            [definition] => return Some(*definition),
            _ => return None,
        }

        let local: Vec<_> = hir
            .styles_defs
            .iter()
            .filter(|definition| {
                owner.is_some_and(|owner| definition.owner.as_deref() == Some(owner))
                    && definition.name.as_deref() == Some(name)
            })
            .map(|definition| (LocalImplicitAttributeCall::Styles, definition.name_range))
            .chain(
                hir.extend_defs
                    .iter()
                    .filter(|definition| {
                        owner.is_some_and(|owner| definition.owner.as_deref() == Some(owner))
                            && definition.name.as_deref() == Some(name)
                    })
                    .map(|definition| (LocalImplicitAttributeCall::Extend, definition.name_range)),
            )
            .collect();
        match local.as_slice() {
            [definition] => Some(*definition),
            _ => None,
        }
    }

    /// Whether the local `@Extend(Component)` call at `callee` extends the
    /// receiver expression ending at `receiver_end`.
    ///
    /// A local function name alone does not make a member call an extension:
    /// the receiver must project to the SDK component result named by the
    /// decorator, the extension name must not already be a real member of that
    /// receiver, and both projections must be complete and unambiguous.
    pub(crate) fn transparent_extend_receiver(
        &self,
        module: &Arc<LoadedModule>,
        text: &str,
        tokens: &[Token],
        callee: usize,
        receiver_end: usize,
        depth: usize,
    ) -> bool {
        if depth > MAX_PROJECTION_DEPTH {
            return false;
        }
        let token = tokens.get(callee);
        let Some(token) = token.filter(|token| token.kind == TokenKind::Ident) else {
            return false;
        };
        let Some(dot) = callee.checked_sub(1) else {
            return false;
        };
        if !matches!(
            tokens.get(dot).map(|token| token.kind),
            Some(TokenKind::Dot | TokenKind::QuestionDot)
        ) {
            return false;
        }
        let Some(member_name) = token_text(text, token) else {
            return false;
        };
        let Some(symbol) = lookup_symbol(
            &module.scope,
            token.range.start(),
            member_name,
            module.namespaces.namespace_at(token.range.start()),
        ) else {
            return false;
        };
        if symbol.kind != SymbolKind::Function {
            return false;
        }
        if !symbol
            .decorators
            .iter()
            .any(|name| matches!(name.as_str(), "Extend" | "AnimatableExtend"))
        {
            return false;
        }
        let Some(file_id) = self.snapshot.file_id_for_path(&module.path) else {
            return false;
        };
        let Some(hir) = arkui_hir_in_file(self.snapshot, file_id) else {
            return false;
        };
        let Some(definition) = hir
            .extend_defs
            .iter()
            .find(|definition| definition.name_range == symbol.name_range)
        else {
            return false;
        };
        let Some(base) = definition.component.as_deref() else {
            return false;
        };
        // A declaration-merged component name can have more than one callable
        // face. This proof accepts only the one declaration group whose result
        // can be compared without choosing an arbitrary site.
        let base_group = self.resolve_group_in(module, base);
        if base_group.len() != 1
            || !self
                .snapshot
                .sdk
                .owns_declaration_path(&base_group[0].module.path)
        {
            return false;
        }
        let Some(base_value) = self.named_value(module, base) else {
            return false;
        };
        let Some(base_signatures) = base_value.call_signatures.as_ref() else {
            return false;
        };
        let Some(first_return) = base_signatures
            .signatures
            .first()
            .map(|signature| &signature.ret)
        else {
            return false;
        };
        if base_signatures
            .signatures
            .iter()
            .any(|signature| signature.result.is_wrapped() || &signature.ret != first_return)
        {
            return false;
        }
        let Some(base_projection) = self.implicit_attribute_projection(module, base) else {
            return false;
        };
        let Some(receiver) = self.project(module, text, tokens, receiver_end, depth) else {
            return false;
        };
        receiver.complete
            && base_projection.complete
            && receiver.ty == base_projection.ty
            && receiver.members.member(member_name).is_none()
    }

    fn implicit_attribute_projection(
        &self,
        module: &Arc<LoadedModule>,
        base: &str,
    ) -> Option<Projection> {
        let value = self.named_value(module, base)?;
        if value.call_signatures.is_some() {
            self.call_result(module, &value)
        } else {
            Some(value)
        }
    }

    /// The result of calling a projected value: its first declared call
    /// signature's return type, and the members of that type.
    ///
    /// A signature whose call result is a **wrapper** — its `async` promise, an
    /// explicit `Promise<T>`, a `T[]`/tuple annotation, as the declaring module
    /// concluded once ([`SurfaceSignature::result`]) — projects **no** members:
    /// the members reachable through a wrapper are the wrapper's own. This
    /// walk records [`Degradation::WrappedResult`] instead of answering a member the
    /// receiver does not carry, and the next step of the chain inherits the same
    /// refusal.
    ///
    /// Every contributing signature is consulted, not only the first: a merged
    /// overload group of which **any** declaration wraps fails closed, because a
    /// call site cannot say which overload it reached.
    fn call_result(&self, module: &Arc<LoadedModule>, callee: &Projection) -> Option<Projection> {
        let signatures = callee.call_signatures.as_ref()?;
        let signature = signatures.signatures.first()?;
        // The return annotation is written in the **callee's** file, so an alias
        // it names resolves there, not in the calling file. A
        // non-alias return type keeps the caller's scope and therefore its
        // historical answer byte for byte.
        let written_in = callee
            .declaration
            .as_ref()
            .map_or_else(|| module.clone(), |declaration| declaration.module.clone());
        let (ret, folded_in, alias_read) = match self.expand_alias_type(&written_in, &signature.ret)
        {
            Some((expanded, scope)) => (expanded, scope, true),
            // A non-alias return type keeps the caller's scope first (the
            // historical answer); the declaring module is the fallback when
            // that names nothing, so `getPromptAction(): PromptAction` still
            // projects the class its own module declares.
            None => (signature.ret.clone(), module.clone(), false),
        };
        let mut degraded = callee.degraded.clone();
        merge_degraded(&mut degraded, &signatures.degraded);
        let members = if signatures
            .signatures
            .iter()
            .any(|signature| signature.result.is_wrapped())
        {
            merge_degraded(&mut degraded, &[Degradation::WrappedResult]);
            empty_surface()
        } else {
            let members = match self.members_of_surface_type(&folded_in, &ret) {
                Some(surface) => surface,
                // An **expanded** alias whose type has no foldable constituent
                // (`type ResourceStr = string | Resource`, an intrinsic union)
                // is a refusal, not an empty face: the client must know the
                // list was not read. A written type keeps the historical empty
                // answer, so 's cases are byte-exact.
                None if alias_read => unresolved_surface(Degradation::UnresolvedType),
                // The caller's scope named no type. For an **SDK** declaration
                // the return annotation's own module is the scope its names
                // mean in, so the chain step must not be dropped because the
                // caller happens not to import the type. A project declaration
                // keeps the fail-closed answer every cross-file identity
                // consumer relies on: an imported receiver's chain is
                // followed only inside the file that spells it.
                None if self.snapshot.sdk.owns_declaration_file(&written_in.path) => self
                    .members_of_surface_type(&written_in, &ret)
                    .unwrap_or_else(empty_surface),
                None => empty_surface(),
            };
            merge_degraded(&mut degraded, &members.degraded);
            members
        };
        let complete = members.complete && degraded.is_empty();
        Some(Projection {
            // A call result names no declaration of its own: the declaration is
            // the callee's (for hover) and the type's (for the next step).
            declaration: None,
            call_signatures: None,
            members,
            ty: ret,
            complete,
            degraded,
        })
    }
}

/// The type parameters visible to a lexical declaration's annotation.
fn enclosing_type_parameters(
    scope: &crate::analysis::scope::Scope,
    position: crate::text::TextPosition,
) -> HashSet<String> {
    let mut parameters = HashSet::new();
    let mut current = scope;
    loop {
        parameters.extend(
            current
                .symbols_at(position)
                .filter(|symbol| symbol.kind == SymbolKind::TypeParameter)
                .map(|symbol| symbol.name.clone()),
        );
        let Some(child) = current
            .child_scopes
            .iter()
            .find(|child| child.range.contains(position))
        else {
            break;
        };
        current = child;
    }
    parameters
}

/// The built-in wrapper whose declared members a primitive or array receiver
/// exposes. The primitive wrappers and the array surface are the only mappings:
/// these are the pinned `lib.es*` interfaces the SDK model already publishes,
/// and the conversion keeps the receiver's type argument for `Array<T>`.
fn builtin_member_receiver(ty: &super::SurfaceType) -> Option<super::SurfaceType> {
    let named = |name: &str| super::SurfaceType::Name {
        path: vec![name.to_string()],
        args: Vec::new(),
    };
    match ty {
        super::SurfaceType::Name { path, args }
            if path.len() == 1 && args.is_empty() && path[0] == "string" =>
        {
            Some(named("String"))
        }
        super::SurfaceType::Name { path, args }
            if path.len() == 1 && args.is_empty() && path[0] == "number" =>
        {
            Some(named("Number"))
        }
        super::SurfaceType::Name { path, args }
            if path.len() == 1 && args.is_empty() && path[0] == "boolean" =>
        {
            Some(named("Boolean"))
        }
        super::SurfaceType::Name { path, args }
            if path.len() == 1 && args.is_empty() && path[0] == "bigint" =>
        {
            Some(named("BigInt"))
        }
        super::SurfaceType::Name { path, args }
            if path.len() == 1 && args.is_empty() && path[0] == "symbol" =>
        {
            Some(named("Symbol"))
        }
        super::SurfaceType::Array(element) => Some(super::SurfaceType::Name {
            path: vec!["Array".to_string()],
            args: vec![(**element).clone()],
        }),
        super::SurfaceType::Literal(literal) => {
            if literal.starts_with(['\'', '"']) {
                Some(named("String"))
            } else if literal == "true" || literal == "false" {
                Some(named("Boolean"))
            } else if literal.ends_with('n') {
                Some(named("BigInt"))
            } else if literal.parse::<f64>().is_ok() {
                Some(named("Number"))
            } else {
                None
            }
        }
        _ => None,
    }
}

struct CallbackSite {
    call_open: usize,
    call_close: usize,
    argument: usize,
    parameter: usize,
}

fn enclosing_callback(tokens: &[Token], parameter_index: usize) -> Option<CallbackSite> {
    for parameter_open in (0..parameter_index).rev() {
        if tokens.get(parameter_open)?.kind != TokenKind::LParen {
            continue;
        }
        let Some(parameter_close) =
            matching_close(tokens, parameter_open, TokenKind::LParen, TokenKind::RParen)
        else {
            continue;
        };
        if parameter_close < parameter_index {
            continue;
        }
        let Some(arrow) = callback_arrow(tokens, parameter_close) else {
            continue;
        };
        let call_open = (0..parameter_open).rev().find(|&open| {
            tokens[open].kind == TokenKind::LParen
                && matching_close(tokens, open, TokenKind::LParen, TokenKind::RParen)
                    .is_some_and(|close| close >= arrow)
        })?;
        let call_close = matching_close(tokens, call_open, TokenKind::LParen, TokenKind::RParen)?;
        return Some(CallbackSite {
            call_open,
            call_close,
            argument: top_level_comma_count(tokens, call_open + 1, arrow),
            parameter: top_level_comma_count(tokens, parameter_open + 1, parameter_index),
        });
    }
    None
}

fn callback_arrow(tokens: &[Token], after_parameters: usize) -> Option<usize> {
    let mut parentheses = 0usize;
    let mut brackets = 0usize;
    let mut angles = 0usize;
    for (index, token) in tokens.iter().enumerate().skip(after_parameters + 1) {
        match token.kind {
            TokenKind::Arrow if parentheses == 0 && brackets == 0 && angles == 0 => {
                return Some(index);
            }
            TokenKind::LParen => parentheses += 1,
            TokenKind::RParen => parentheses = parentheses.checked_sub(1)?,
            TokenKind::LBracket => brackets += 1,
            TokenKind::RBracket => brackets = brackets.checked_sub(1)?,
            TokenKind::Lt => angles += 1,
            TokenKind::Gt => angles = angles.saturating_sub(1),
            TokenKind::Semi | TokenKind::LBrace | TokenKind::Eof => return None,
            _ => {}
        }
    }
    None
}

fn matching_close(
    tokens: &[Token],
    open: usize,
    open_kind: TokenKind,
    close_kind: TokenKind,
) -> Option<usize> {
    if tokens.get(open)?.kind != open_kind {
        return None;
    }
    let mut depth = 0usize;
    for (index, token) in tokens.iter().enumerate().skip(open) {
        if token.kind == open_kind {
            depth += 1;
        } else if token.kind == close_kind {
            depth = depth.checked_sub(1)?;
            if depth == 0 {
                return Some(index);
            }
        }
    }
    None
}

fn top_level_comma_count(tokens: &[Token], start: usize, end: usize) -> usize {
    let mut parentheses = 0usize;
    let mut brackets = 0usize;
    let mut braces = 0usize;
    let mut angles = 0usize;
    let mut count = 0usize;
    for token in tokens.iter().take(end).skip(start) {
        match token.kind {
            TokenKind::LParen => parentheses += 1,
            TokenKind::RParen => parentheses = parentheses.saturating_sub(1),
            TokenKind::LBracket => brackets += 1,
            TokenKind::RBracket => brackets = brackets.saturating_sub(1),
            TokenKind::LBrace => braces += 1,
            TokenKind::RBrace => braces = braces.saturating_sub(1),
            TokenKind::Lt => angles += 1,
            TokenKind::Gt => angles = angles.saturating_sub(1),
            TokenKind::Comma if parentheses == 0 && brackets == 0 && braces == 0 && angles == 0 => {
                count += 1;
            }
            _ => {}
        }
    }
    count
}

fn call_argument_count(tokens: &[Token], open: usize, close: usize) -> Option<usize> {
    if tokens.get(open)?.kind != TokenKind::LParen
        || tokens.get(close)?.kind != TokenKind::RParen
        || close <= open
    {
        return None;
    }
    if close == open + 1 {
        return Some(0);
    }
    Some(top_level_comma_count(tokens, open + 1, close) + 1)
}

fn signature_accepts_arity(signature: &SurfaceSignature, argument_count: usize) -> bool {
    let required = signature
        .parameters
        .iter()
        .filter(|parameter| !parameter.optional && !parameter.rest)
        .count();
    let rest = signature.parameters.iter().any(|parameter| parameter.rest);
    required <= argument_count && (rest || argument_count <= signature.parameters.len())
}

fn array_element_type(ty: &SurfaceType) -> Option<SurfaceType> {
    match ty {
        SurfaceType::Array(element) => Some((**element).clone()),
        SurfaceType::Name { path, args } if matches!(path.as_slice(), [name] if matches!(name.as_str(), "Array" | "ReadonlyArray")) => {
            args.first().cloned()
        }
        _ => None,
    }
}

/// The last token of a local declarator's initializer.
///
/// The lexer has no newline token, so a source with automatic semicolon
/// insertion otherwise lets an initializer run through the following statement
/// until some unrelated delimiter. A line break after a complete expression
/// and before a token that cannot continue it is therefore the boundary.
fn declaration_initializer_end(text: &str, tokens: &[Token], start: usize) -> Option<usize> {
    tokens.get(start)?;
    let mut depth = 0usize;
    let mut last = start;
    let mut type_arguments_end = None;
    for (index, token) in tokens.iter().enumerate().skip(start) {
        if type_arguments_end.is_some_and(|end| index > end) {
            type_arguments_end = None;
        }
        let in_type_arguments = type_arguments_end.is_some_and(|end| index <= end);
        if !in_type_arguments
            && depth == 0
            && token.kind == TokenKind::Lt
            && let Some(close) = type_arguments_close(tokens, index)
            && tokens.get(close + 1).map(|token| token.kind) == Some(TokenKind::LParen)
        {
            type_arguments_end = Some(close);
        }
        if index > start && depth == 0 {
            let previous = &tokens[index - 1];
            let between =
                text.get(usize::from(previous.range.end())..usize::from(token.range.start()));
            if between.is_some_and(|between| between.chars().any(|ch| matches!(ch, '\n' | '\r')))
                && can_end_statement(previous.kind)
                && !continues_expression_after_line_break(text, token)
            {
                return Some(last);
            }
        }
        match token.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                if depth == 0 {
                    return Some(last);
                }
                depth -= 1;
            }
            TokenKind::Semi | TokenKind::Comma if depth == 0 && !in_type_arguments => {
                return Some(last);
            }
            TokenKind::Eof => return (last != index).then_some(last),
            _ => {}
        }
        last = index;
    }
    Some(last)
}

/// Whether an initializer's parsed root expression is a function value.
///
/// The CST distinguishes a generic-argument comma from a sequence-expression
/// comma and a comparison from angle brackets. A sequence uses its final
/// expression, parentheses pass through, and conditionals/binary expressions
/// fail closed when any branch is callable. Nested callbacks inside a call stay
/// behind that call and keep their enclosing call-result projection.
pub(crate) fn initializer_is_callable(
    snapshot: &crate::analysis::snapshot::AnalysisSnapshot,
    path: &Path,
    tokens: &[Token],
    start: usize,
    end: usize,
) -> bool {
    let (Some(first), Some(last)) = (tokens.get(start), tokens.get(end)) else {
        return true;
    };
    let range = TextRange::new(first.range.start(), last.range.end());
    let Some(file_id) = snapshot.file_id_for_path(path) else {
        return true;
    };
    let Some(parsed) = snapshot.parse_id(file_id) else {
        return true;
    };
    let Some((root, position)) = initializer_expression_node(&parsed.output.green, range) else {
        return true;
    };
    expression_node_is_callable(&root, position)
}

fn initializer_expression_node(
    syntax: &GreenNode,
    target: TextRange,
) -> Option<(GreenNode, TextPosition)> {
    let mut exact = None;
    let mut prefix = None;
    let mut stack = vec![(syntax.clone(), TextPosition::default())];
    while let Some((node, start)) = stack.pop() {
        let end = start + node.text_len();
        let range = TextRange::new(start, end);
        if range.end() < target.start() || target.end() < range.start() {
            continue;
        }
        if range == target && expression_syntax(node.kind()) {
            exact = Some((node.clone(), start));
        } else if range.start() == target.start()
            && range.end() >= target.end()
            && expression_syntax(node.kind())
            && prefix
                .as_ref()
                .is_none_or(|(_, _, prefix_end)| range.end() > *prefix_end)
        {
            prefix = Some((node.clone(), start, range.end()));
        }
        let mut children: Vec<_> = children_with_ranges(&node, start)
            .into_iter()
            .filter_map(|(child, range)| match child {
                GreenElement::Node(child)
                    if range.end() >= target.start() && target.end() >= range.start() =>
                {
                    Some((child, range.start()))
                }
                _ => None,
            })
            .collect();
        children.reverse();
        stack.extend(children);
    }
    // The token-level boundary stops at a type-argument comma. Prefer the
    // widest parsed expression with the same start so the call can complete.
    exact.or_else(|| prefix.map(|(node, start, _)| (node, start)))
}

fn expression_syntax(kind: SyntaxKind) -> bool {
    matches!(
        kind,
        SyntaxKind::IdentifierExpression
            | SyntaxKind::LiteralExpression
            | SyntaxKind::ParenthesizedExpression
            | SyntaxKind::ArrayExpression
            | SyntaxKind::ObjectExpression
            | SyntaxKind::PrefixUnaryExpression
            | SyntaxKind::YieldExpression
            | SyntaxKind::PostfixUpdateExpression
            | SyntaxKind::NonNullExpression
            | SyntaxKind::BinaryExpression
            | SyntaxKind::ConditionalExpression
            | SyntaxKind::AssignmentExpression
            | SyntaxKind::SequenceExpression
            | SyntaxKind::ArrowFunctionExpression
            | SyntaxKind::NewExpression
            | SyntaxKind::TemplateExpression
            | SyntaxKind::TaggedTemplateExpression
            | SyntaxKind::TypeAssertionExpression
            | SyntaxKind::SatisfiesExpression
            | SyntaxKind::CallExpression
            | SyntaxKind::ExpressionWithTypeArguments
            | SyntaxKind::MemberExpression
            | SyntaxKind::ElementAccessExpression
            | SyntaxKind::OptionalChainExpression
            | SyntaxKind::FunctionExpression
            | SyntaxKind::ClassExpression
            | SyntaxKind::EtsComponentExpression
            | SyntaxKind::ErrorExpression
    )
}

fn expression_node_is_callable(node: &GreenNode, start: TextPosition) -> bool {
    match node.kind() {
        SyntaxKind::ArrowFunctionExpression | SyntaxKind::FunctionExpression => true,
        SyntaxKind::ErrorExpression => true,
        SyntaxKind::ParenthesizedExpression => direct_expression_children(node, start)
            .first()
            .is_some_and(|(child, position)| expression_node_is_callable(child, *position)),
        SyntaxKind::SequenceExpression => direct_expression_children(node, start)
            .last()
            .is_some_and(|(child, position)| expression_node_is_callable(child, *position)),
        SyntaxKind::ConditionalExpression
        | SyntaxKind::BinaryExpression
        | SyntaxKind::AssignmentExpression => direct_expression_children(node, start)
            .into_iter()
            .any(|(child, position)| expression_node_is_callable(&child, position)),
        SyntaxKind::NonNullExpression
        | SyntaxKind::TypeAssertionExpression
        | SyntaxKind::SatisfiesExpression => direct_expression_children(node, start)
            .first()
            .is_some_and(|(child, position)| expression_node_is_callable(child, *position)),
        _ => false,
    }
}

fn direct_expression_children(
    node: &GreenNode,
    start: TextPosition,
) -> Vec<(GreenNode, TextPosition)> {
    children_with_ranges(node, start)
        .into_iter()
        .filter_map(|(child, range)| match child {
            GreenElement::Node(child) if expression_syntax(child.kind()) => {
                Some((child, range.start()))
            }
            _ => None,
        })
        .collect()
}

fn can_end_statement(kind: TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::Ident
            | TokenKind::PrivateIdent
            | TokenKind::Number
            | TokenKind::BigInt
            | TokenKind::String
            | TokenKind::Regex
            | TokenKind::Template
            | TokenKind::TemplateTail
            | TokenKind::RParen
            | TokenKind::RBracket
            | TokenKind::RBrace
            | TokenKind::PlusPlus
            | TokenKind::MinusMinus
    )
}

fn continues_expression_after_line_break(text: &str, token: &Token) -> bool {
    match token.kind {
        TokenKind::Ident => text
            .get(usize::from(token.range.start())..usize::from(token.range.end()))
            .is_some_and(|word| matches!(word, "as" | "in" | "instanceof" | "of" | "satisfies")),
        TokenKind::Template | TokenKind::TemplateHead => true,
        TokenKind::At
        | TokenKind::LBrace
        | TokenKind::LParen
        | TokenKind::LBracket
        | TokenKind::Comma
        | TokenKind::Dot
        | TokenKind::QuestionDot
        | TokenKind::Colon
        | TokenKind::Question
        | TokenKind::QuestionQuestion
        | TokenKind::QuestionQuestionEq
        | TokenKind::Arrow
        | TokenKind::Exclamation
        | TokenKind::Tilde
        | TokenKind::Amp
        | TokenKind::Pipe
        | TokenKind::Caret
        | TokenKind::Percent
        | TokenKind::Star
        | TokenKind::StarStar
        | TokenKind::Slash
        | TokenKind::Plus
        | TokenKind::Minus
        | TokenKind::Lt
        | TokenKind::Gt
        | TokenKind::LtLt
        | TokenKind::GtGt
        | TokenKind::GtGtGt
        | TokenKind::Eq
        | TokenKind::EqEq
        | TokenKind::EqEqEq
        | TokenKind::BangEq
        | TokenKind::BangEqEq
        | TokenKind::LtEq
        | TokenKind::GtEq
        | TokenKind::AmpAmp
        | TokenKind::PipePipe
        | TokenKind::AmpAmpEq
        | TokenKind::PipePipeEq
        | TokenKind::PlusEq
        | TokenKind::MinusEq
        | TokenKind::StarEq
        | TokenKind::SlashEq
        | TokenKind::PercentEq
        | TokenKind::StarStarEq
        | TokenKind::AmpEq
        | TokenKind::PipeEq
        | TokenKind::CaretEq
        | TokenKind::LtLtEq
        | TokenKind::GtGtEq
        | TokenKind::GtGtGtEq => true,
        _ => false,
    }
}

#[derive(Clone, Copy)]
enum LocalImplicitAttributeCall {
    Extend,
    Styles,
}

/// The name token of the innermost struct decorated as a custom component
/// instance (see [`COMPONENT_STRUCT_DECORATORS`](crate::analysis::arkui::COMPONENT_STRUCT_DECORATORS))
/// whose span contains `at`.
///
/// The walk descends into members so a struct nested in another item still
/// counts; the innermost match wins, because that is the instance `this` names.
fn enclosing_component_struct(
    items: &[crate::syntax::Item],
    at: crate::text::TextPosition,
) -> Option<crate::text::TextRange> {
    let mut found = None;
    for item in items {
        if !item.range.contains(at) {
            continue;
        }
        if item.kind == crate::syntax::ItemKind::Struct
            && item.decorators.iter().any(|decorator| {
                crate::analysis::arkui::COMPONENT_STRUCT_DECORATORS
                    .contains(&decorator.name.as_str())
            })
        {
            found = item.name_range;
        }
        if let Some(inner) = enclosing_component_struct(&item.members, at) {
            found = Some(inner);
        }
    }
    found
}

/// The recursion bound of one projection walk. A pathological parenthesized or
/// grouped nest degrades to `None` rather than recursing without bound.
pub const MAX_PROJECTION_DEPTH: usize = 64;

/// The number of expression links one definition/Rename proof will follow.
/// This matches the navigation layer's shared proof budget.
const MAX_MEMBER_CHAIN_DEPTH: usize = 4;

/// The signatures of a member: its declared overloads, or — for a property
/// whose declared type is a function type — one synthesized signature so a call
/// on it still projects its result.
fn member_signatures(member: &SurfaceMember) -> Option<SignatureSurface> {
    if !member.signatures.is_empty() {
        return Some(SignatureSurface {
            signatures: member.signatures.clone(),
            complete: true,
            degraded: Vec::new(),
        });
    }
    let SurfaceType::Function { parameters, ret } = &member.ty else {
        return None;
    };
    let parameters: Vec<SurfaceParameter> = parameters
        .iter()
        .map(|ty| SurfaceParameter {
            label: render_surface_type(ty),
            optional: false,
            rest: false,
            default: None,
            ty: ty.clone(),
        })
        .collect();
    // This signature is synthesized from a function-typed property's declared
    // type, so the declaration has no callable header of its own; the closest
    // honest value is the member name through the synthesized parameter list
    // (the declared parameter names were erased by `SurfaceType`). `label`
    // below still carries the full declared function type, so the
    // `label == declaration_label + return type` relation that holds at
    // `render_callable` does **not** hold here — the documented exception on
    // [`SurfaceSignature::declaration_label`].
    let declaration_label = format!(
        "{}({})",
        member.name,
        parameters
            .iter()
            .map(|parameter| parameter.label.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    );
    Some(SignatureSurface {
        signatures: vec![SurfaceSignature {
            label: render_surface_type(&member.ty),
            declaration_label,
            parameters,
            return_type: Some(render_surface_type(ret)),
            ret: (**ret).clone(),
            has_body: false,
            accessor: None,
            type_parameters: Vec::new(),
            type_parameter_constraints: Vec::new(),
            // A property whose declared type is a function type: nothing spells
            // an `async` modifier or a wrapper annotation around it, so the call
            // hands out `ret` itself.
            result: CallResult::Direct,
        }],
        complete: true,
        degraded: Vec::new(),
    })
}

/// The empty member surface: no member, and complete (an empty surface the
/// declaration actually has is not a degradation).
fn empty_surface() -> Rc<MemberSurface> {
    Rc::new(MemberSurface {
        members: Vec::new(),
        has_index_signature: false,
        allows_unlisted_keys: false,
        complete: true,
        degraded: Vec::new(),
    })
}

/// An empty surface that is **not** complete: the receiver's type was an alias
/// this stage expanded, and its expanded face could not be folded (an intrinsic
/// constituent, a cycle, a depth bound). The list carries no member, and the
/// client is told the list was not read instead of being handed an empty answer
/// as if it were the whole one.
fn unresolved_surface(degradation: Degradation) -> Rc<MemberSurface> {
    Rc::new(MemberSurface {
        members: Vec::new(),
        has_index_signature: false,
        allows_unlisted_keys: false,
        complete: false,
        degraded: vec![degradation],
    })
}

/// The name of the innermost class-like or namespace-like symbol whose span
/// contains `offset`.
fn enclosing_container_name(
    scope: &crate::analysis::scope::Scope,
    offset: crate::text::TextPosition,
) -> Option<&str> {
    for symbol in &scope.symbols {
        if symbol.range.contains(offset) && is_container_symbol(symbol.kind) {
            return nested_container_name(symbol, offset).or(Some(symbol.name.as_str()));
        }
    }
    None
}

fn nested_container_name(
    symbol: &crate::analysis::symbol::Symbol,
    offset: crate::text::TextPosition,
) -> Option<&str> {
    for child in &symbol.children {
        if child.range.contains(offset) && is_container_symbol(child.kind) {
            return nested_container_name(child, offset).or(Some(child.name.as_str()));
        }
    }
    None
}

fn is_container_symbol(kind: SymbolKind) -> bool {
    matches!(
        kind,
        SymbolKind::Class
            | SymbolKind::Struct
            | SymbolKind::Interface
            | SymbolKind::Annotation
            | SymbolKind::Enum
            | SymbolKind::Namespace
            | SymbolKind::Module
    )
}

/// The index of the bracket/brace/paren that opens the group closed at `close`,
/// matching **by kind** so a brace inside a call argument cannot be mistaken for
/// the paren that closes a trailing UI body.
fn matching_open(tokens: &[Token], close: usize) -> Option<usize> {
    let mut stack: Vec<TokenKind> = Vec::new();
    for index in (0..=close).rev() {
        let expected = match tokens[index].kind {
            TokenKind::RParen => TokenKind::LParen,
            TokenKind::RBracket => TokenKind::LBracket,
            TokenKind::RBrace => TokenKind::LBrace,
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => {
                let expected = stack.pop()?;
                if tokens[index].kind != expected {
                    return None;
                }
                if stack.is_empty() {
                    return Some(index);
                }
                continue;
            }
            _ => continue,
        };
        stack.push(expected);
    }
    None
}

/// Whether this exact name is read in a truthy `if`/`while` branch whose
/// condition is only that name. The proof is syntactic because the inference
/// facade can lose a generic constructor's type before flow narrowing runs.
fn truthy_guard_excludes_nullish(text: &str, tokens: &[Token], end: usize, name: &str) -> bool {
    if tokens
        .get(end)
        .is_none_or(|token| token.kind != TokenKind::Ident || token_text(text, token) != Some(name))
    {
        return false;
    }
    let mut nested_braces = 0usize;
    for index in (0..end).rev() {
        match tokens[index].kind {
            TokenKind::RBrace => nested_braces += 1,
            TokenKind::LBrace if nested_braces > 0 => nested_braces -= 1,
            TokenKind::LBrace => {
                let Some(close) = index.checked_sub(1) else {
                    return false;
                };
                if tokens[close].kind != TokenKind::RParen {
                    continue;
                }
                let Some(open) = matching_open(tokens, close) else {
                    continue;
                };
                let Some(keyword) = open.checked_sub(1) else {
                    continue;
                };
                let condition = &tokens[open + 1..close];
                let is_if = token_text(text, &tokens[keyword]) == Some("if")
                    || token_text(text, &tokens[keyword]) == Some("while");
                if is_if
                    && condition.len() == 1
                    && condition[0].kind == TokenKind::Ident
                    && token_text(text, &condition[0]) == Some(name)
                    && !writes_binding(tokens, text, index + 1, end, name)
                {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// Whether `[start, end)` writes the binding `name`. A guard proof is withdrawn
/// after a write because the synthetic initializer projection is then stale.
fn writes_binding(tokens: &[Token], text: &str, start: usize, end: usize, name: &str) -> bool {
    tokens
        .iter()
        .take(end)
        .skip(start)
        .enumerate()
        .any(|(offset, token)| {
            token.kind == TokenKind::Ident
                && token_text(text, token) == Some(name)
                && tokens.get(start + offset + 1).is_some_and(|next| {
                    matches!(
                        next.kind,
                        TokenKind::Eq
                            | TokenKind::QuestionQuestionEq
                            | TokenKind::AmpAmpEq
                            | TokenKind::PipePipeEq
                            | TokenKind::PlusPlus
                            | TokenKind::MinusMinus
                            | TokenKind::PlusEq
                            | TokenKind::MinusEq
                            | TokenKind::StarEq
                            | TokenKind::SlashEq
                            | TokenKind::PercentEq
                            | TokenKind::StarStarEq
                            | TokenKind::AmpEq
                            | TokenKind::PipeEq
                            | TokenKind::CaretEq
                            | TokenKind::LtLtEq
                            | TokenKind::GtGtEq
                            | TokenKind::GtGtGtEq
                    )
                })
        })
}

/// Remove `null`/`undefined` from a union after a proof that the read cannot
/// observe either value.
fn without_nullish(ty: &super::SurfaceType) -> Option<super::SurfaceType> {
    let super::SurfaceType::Union(constituents) = ty else {
        return None;
    };
    let mut changed = false;
    let mut retained = Vec::new();
    for constituent in constituents {
        let is_nullish = matches!(
            constituent,
            super::SurfaceType::Name { path, args }
                if args.is_empty()
                    && matches!(path.as_slice(), [name] if matches!(name.as_str(), "null" | "undefined"))
        );
        changed |= is_nullish;
        if !is_nullish {
            retained.push(constituent.clone());
        }
    }
    if !changed {
        return None;
    }
    match retained.len() {
        0 => None,
        1 => retained.pop(),
        _ => Some(super::SurfaceType::Union(retained)),
    }
}

/// Whether the token run `[start, end)` contains a binary/assignment operator at
/// nesting depth zero — the shape this walk does not model inside parentheses.
fn contains_top_level_operator(tokens: &[Token], start: usize, end: usize) -> bool {
    let mut depth = 0u32;
    for token in tokens.iter().take(end).skip(start) {
        match token.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                depth = depth.saturating_sub(1);
            }
            TokenKind::Plus
            | TokenKind::Minus
            | TokenKind::Star
            | TokenKind::Slash
            | TokenKind::Percent
            | TokenKind::AmpAmp
            | TokenKind::PipePipe
            | TokenKind::QuestionQuestion
            | TokenKind::Eq
            | TokenKind::EqEq
            | TokenKind::EqEqEq
            | TokenKind::BangEq
            | TokenKind::BangEqEq
            | TokenKind::Lt
            | TokenKind::Gt
            | TokenKind::LtEq
            | TokenKind::GtEq
            | TokenKind::Comma
            | TokenKind::Question
            | TokenKind::Colon
                if depth == 0 =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

/// Whether the callee ending at `end` is preceded by `new`.
///
/// A construction names an instance of the callee's type even when the class
/// declares no explicit constructor. The ordinary call-result projection only
/// has call signatures to follow, so the construction walk returns the callee
/// projection itself instead.
fn construction_callee(tokens: &[Token], text: &str, end: usize) -> bool {
    let mut index = end;
    while index >= 2
        && matches!(
            tokens[index - 1].kind,
            TokenKind::Dot | TokenKind::QuestionDot
        )
        && tokens[index - 2].kind == TokenKind::Ident
    {
        index -= 2;
    }
    index > 0
        && tokens[index - 1].kind == TokenKind::Ident
        && token_text(text, &tokens[index - 1]) == Some("new")
}

/// The end of the callee immediately before an argument list, skipping an
/// optional type-argument list (`Map<string, Value>(...)`).
fn callee_end_before_arguments(tokens: &[Token], open: usize) -> Option<usize> {
    let close = open.checked_sub(1)?;
    let mut depth = match tokens.get(close)?.kind {
        TokenKind::Gt => 1usize,
        TokenKind::GtGt => 2,
        TokenKind::GtGtGt => 3,
        _ => return Some(close),
    };
    let mut index = close.checked_sub(1)?;
    loop {
        match tokens.get(index)?.kind {
            TokenKind::Lt => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return index.checked_sub(1);
                }
            }
            TokenKind::Gt => depth += 1,
            TokenKind::GtGt => depth += 2,
            TokenKind::GtGtGt => depth += 3,
            _ => {}
        }
        index = index.checked_sub(1)?;
    }
}

/// The closing `>` of the balanced type-argument list opened at `open`.
fn type_arguments_close(tokens: &[Token], open: usize) -> Option<usize> {
    if tokens.get(open)?.kind != TokenKind::Lt {
        return None;
    }
    let mut depth = 1usize;
    for (index, token) in tokens.iter().enumerate().skip(open + 1) {
        match token.kind {
            TokenKind::Lt => depth += 1,
            TokenKind::Gt => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(index);
                }
            }
            TokenKind::GtGt => {
                depth = depth.checked_sub(2)?;
                if depth == 0 {
                    return Some(index);
                }
            }
            TokenKind::GtGtGt => {
                depth = depth.checked_sub(3)?;
                if depth == 0 {
                    return Some(index);
                }
            }
            TokenKind::Semi | TokenKind::Eof => return None,
            _ => {}
        }
    }
    None
}

/// The first token of the dotted name ending at `end`.
fn qualified_name_start(tokens: &[Token], end: usize) -> Option<usize> {
    if tokens.get(end)?.kind != TokenKind::Ident {
        return None;
    }
    let mut start = end;
    while start >= 2
        && matches!(
            tokens[start - 1].kind,
            TokenKind::Dot | TokenKind::QuestionDot
        )
        && tokens[start - 2].kind == TokenKind::Ident
    {
        start -= 2;
    }
    Some(start)
}

/// The source text of one token, or `None` when its range is not on a character
/// boundary (which the lexer never produces).
fn token_text<'a>(text: &'a str, token: &Token) -> Option<&'a str> {
    let start = usize::from(token.range.start());
    let end = usize::from(token.range.end());
    text.get(start..end)
}

/// Record a degradation once, in first-seen order.
fn merge_degraded(into: &mut Vec<Degradation>, from: &[Degradation]) {
    for reason in from {
        if !into.contains(reason) {
            into.push(*reason);
        }
    }
}
