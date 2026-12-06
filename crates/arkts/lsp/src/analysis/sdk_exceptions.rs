use std::sync::Arc;

use crate::analysis::body::{
    BodyMap, DefWithBody, Expr, ExprId, Lit, Pat, PatId, TypeRef, TypeRefId, UnaryOp, child_exprs,
};
use crate::analysis::diagnostics::{Diagnostic, DiagnosticCode, Severity};
use crate::analysis::infer::{NominalAt, nominal_in_file_with_module_body};
use crate::analysis::module_graph::{LoadedModule, ModuleGraph};
use crate::analysis::scope::lookup_symbol;
use crate::analysis::sdk_surface::{
    ApiVersion, MAX_ALIAS_DEPTH, SdkSurface, SurfaceDecl, SurfaceMemberShape, SurfaceType,
    is_intrinsic_type_name,
};
use crate::analysis::semantics::Semantics;
use crate::analysis::snapshot::AnalysisSnapshot;
use crate::analysis::symbol::SymbolKind;
use crate::base_db::FileId;
use crate::syntax::ast::ItemKind;
use crate::syntax::{Token, TokenKind};
use crate::text::TextRange;

pub(crate) fn diagnostics(
    snapshot: &AnalysisSnapshot,
    file: FileId,
    bodies: &BodyMap,
    struct_bodies: Option<&BodyMap>,
    semantics: &Semantics<'_, '_>,
    tokens: &[Token],
) -> Vec<Diagnostic> {
    let Some(path) = snapshot.path(file) else {
        return Vec::new();
    };
    if snapshot.sdk.declaration_roots().is_empty() || snapshot.sdk.owns_declaration_file(&path) {
        return Vec::new();
    }
    let Some(module) = semantics.graph().load(&path) else {
        return Vec::new();
    };
    let surface = semantics.surface();
    // The shared body map owns no struct member body (its type-stage/inference
    // consumers predate structs being checked as class instances), so the
    // failing sites inside component methods live in a scoped map lowered for
    // this stage alone.
    let struct_defs = struct_bodies.into_iter().flat_map(|map| map.defs().iter());
    let mut result = Vec::new();
    for def in bodies
        .defs()
        .iter()
        .chain(bodies.module_def())
        .chain(struct_defs)
    {
        let Some(root) = def.body.root_expr else {
            continue;
        };
        let mut pending = vec![(root, false, false)];
        while let Some((id, in_try, awaited)) = pending.pop() {
            if snapshot.cancelled() {
                return Vec::new();
            }
            let expr = &def.body.exprs[id.index()];
            if let Expr::Call { callee, args, .. } = expr {
                let env = ThrowEnv {
                    snapshot,
                    graph: semantics.graph(),
                    surface: &surface,
                };
                if let Some(bound) = bound_callee(&env, &module, bodies, tokens, def, *callee)
                    && let Some(shape) =
                        throwing_callee(&env, &module, bodies, tokens, &bound, def, args)
                {
                    let code = match shape {
                        ThrowShape::CallbackHandled => None,
                        ThrowShape::Promise if awaited => {
                            (!in_try).then_some(DiagnosticCode::SdkExceptionUnhandled)
                        }
                        ThrowShape::Promise if chain_outermost(def, tokens, id) => {
                            Some(DiagnosticCode::SdkAsyncExceptionUnhandled)
                        }
                        ThrowShape::Promise => None,
                        ThrowShape::Synchronous => {
                            (!in_try).then_some(DiagnosticCode::SdkExceptionUnhandled)
                        }
                    };
                    if let Some(code) = code {
                        result.push(Diagnostic::new(
                            code,
                            Severity::Warning,
                            bound.range,
                            "Function may throw exceptions. Special handling is required.",
                        ));
                    }
                }
            }
            match expr {
                Expr::Try {
                    block,
                    catch_block,
                    finally_block,
                    ..
                } => {
                    pending.extend(block.map(|block| (block, true, awaited)));
                    pending.extend(catch_block.map(|catch| (catch, in_try, awaited)));
                    pending.extend(finally_block.map(|finally| (finally, in_try, awaited)));
                }
                Expr::Arrow(callable) | Expr::Function(callable) => {
                    // The reference linter follows syntax ancestry for `try`
                    // handling, including through a callback body.
                    pending.extend(callable.body.map(|body| (body, in_try, false)));
                }
                Expr::Component {
                    call,
                    body,
                    attributes,
                } => {
                    pending.push((*call, in_try, awaited));
                    pending.extend(body.map(|body| (body, in_try, awaited)));
                    pending.extend(
                        attributes
                            .iter()
                            .map(|attribute| (*attribute, in_try, awaited)),
                    );
                }
                Expr::Unary {
                    op: UnaryOp::Await,
                    operand,
                } => pending.push((*operand, in_try, true)),
                Expr::Paren(inner) => pending.push((*inner, in_try, awaited)),
                Expr::Call { callee, args, .. } => {
                    pending.push((*callee, in_try, false));
                    pending.extend(args.iter().map(|argument| (*argument, in_try, false)));
                }
                _ => pending.extend(
                    child_exprs(expr)
                        .into_iter()
                        .map(|child| (child, in_try, awaited)),
                ),
            }
        }
    }
    result
}

/// Whether the asynchronous call `id` is **not itself the receiver of another call**.
///
/// A Promise call continued by another call (`api().then(…)`, `api().catch(…)`)
/// exposes no synchronous throw site: the continuation owns the asynchronous
/// failure. A synchronous call result remains reportable at the call that may
/// throw, even when that result is then read through another call.
fn chain_outermost(def: &DefWithBody, tokens: &[Token], id: ExprId) -> bool {
    let Some(range) = def.source_map.expr_range(id) else {
        return false;
    };
    let next = tokens.partition_point(|token| token.range.start() < range.end());
    let Some(dot) = tokens.get(next) else {
        return true;
    };
    if !matches!(dot.kind, TokenKind::Dot | TokenKind::QuestionDot) {
        return true;
    }
    // `receiver.member(` means this call's result is *called*; a property read
    // (`receiver.size`) leaves this call as the expression's last throwing
    // step and stays reportable.
    // `?.` may be one token; the member spelling is irrelevant, only whether
    // it is followed by an argument list.
    tokens.get(next + 1).is_some_and(|_| {
        tokens
            .get(next + 2)
            .is_none_or(|after| after.kind != TokenKind::LParen)
    })
}

/// The read-only request state a throw-site decision needs: the snapshot, its
/// module graph and the one SDK surface over both.
struct ThrowEnv<'a, 'g, 's> {
    snapshot: &'a AnalysisSnapshot,
    graph: &'g ModuleGraph<'a>,
    surface: &'s SdkSurface<'a, 'g>,
}

/// A bound call whose declaration declares a structured `@throws`, with the
/// shape the reference checker separates: a promise-returning overload is an
/// asynchronous rejection (`addAsyncCatch`), every other one a synchronous
/// throw (`addTryCatch`).
struct BoundCall {
    declaration: SurfaceDecl,
    range: TextRange,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ThrowShape {
    Synchronous,
    Promise,
    CallbackHandled,
}

struct CallSite<'a> {
    callee: ExprId,
    args: &'a [ExprId],
    awaited: bool,
}

fn bound_callee(
    env: &ThrowEnv<'_, '_, '_>,
    module: &Arc<LoadedModule>,
    bodies: &BodyMap,
    tokens: &[Token],
    def: &DefWithBody,
    callee: ExprId,
) -> Option<BoundCall> {
    let range = def.source_map.expr_range(callee)?;
    let end = tokens
        .partition_point(|token| token.range.start() < range.end())
        .checked_sub(1)?;
    let name = tokens.get(end)?;
    if name.kind != TokenKind::Ident {
        return None;
    }
    let declaration = surface_callee(env.surface, module, tokens, range, end).or_else(|| {
        let Expr::Member {
            object,
            name: Some(name),
            ..
        } = &def.body.exprs[callee.index()]
        else {
            return None;
        };
        let receiver = def.source_map.expr_range(*object)?;
        let at = tokens
            .get(
                tokens
                    .partition_point(|token| token.range.start() < receiver.end())
                    .checked_sub(1)?,
            )?
            .range
            .start();
        let file = env.snapshot.file_id_for_path(&module.path)?;
        nominal_member(env.snapshot, env.graph, env.surface, file, at, name)
            .or_else(|| projected_member(env.surface, module, tokens, def, *object, name))
            .or_else(|| class_field_member(bodies, env.surface, module, def, *object, name))
            .or_else(|| bound_member(env, bodies, module, tokens, def, *object, name))
            .or_else(|| expression_member(env, bodies, module, tokens, def, *object, name))
    })?;
    if !env
        .snapshot
        .sdk
        .owns_declaration_file(&declaration.module.path)
    {
        return None;
    }
    Some(BoundCall {
        declaration,
        range: name.range,
    })
}

fn projected_member(
    surface: &SdkSurface<'_, '_>,
    module: &Arc<LoadedModule>,
    tokens: &[Token],
    def: &DefWithBody,
    receiver: ExprId,
    member: &str,
) -> Option<SurfaceDecl> {
    let range = def.source_map.expr_range(receiver)?;
    let end = tokens
        .partition_point(|token| token.range.start() < range.end())
        .checked_sub(1)?;
    let expression = surface.project_expression(module, module.document.text(), tokens, end)?;
    if let Some(member) = surface.member_of_type(module, &without_nullish(expression.ty), member) {
        return Some(member.declaration);
    }
    let declaration = expression.declaration?;
    for returned in surface.initializer_call_return_declarations(&declaration) {
        let ty = SurfaceType::Name {
            path: returned.name.clone().into_iter().collect(),
            args: Vec::new(),
        };
        if let Some(member) = surface.member_of_type(&returned.module, &ty, member) {
            return Some(member.declaration);
        }
    }
    None
}

fn class_field_member(
    bodies: &BodyMap,
    surface: &SdkSurface<'_, '_>,
    module: &Arc<LoadedModule>,
    def: &DefWithBody,
    receiver: ExprId,
    member: &str,
) -> Option<SurfaceDecl> {
    let Expr::Member {
        object,
        name: Some(field),
        ..
    } = def.body.exprs.get(receiver.index())?
    else {
        return None;
    };
    if !matches!(def.body.exprs.get(object.index())?, Expr::This) {
        return None;
    }
    let class = def.owner.enclosing_class()?;
    let class_name = bodies.tree().get(class)?.name.as_deref()?;
    let type_ref = bodies.type_member_ref(class_name, field)?.type_ref;
    let module_def = bodies.module_def()?;
    declared_member(surface, module, module_def, type_ref, member).or_else(|| {
        surface_type_from_ref(&module_def.body, type_ref)
            .and_then(|ty| surface.member_of_type(module, &ty, member))
            .map(|member| member.declaration)
    })
}

fn without_nullish(ty: SurfaceType) -> SurfaceType {
    match ty {
        SurfaceType::Union(constituents) => {
            let mut meaningful: Vec<_> = constituents
                .into_iter()
                .map(without_nullish)
                .filter(|constituent| {
                    !matches!(
                        constituent,
                        SurfaceType::Name { path, args }
                            if args.is_empty()
                                && path.len() == 1
                                && matches!(path[0].as_str(), "null" | "undefined")
                    )
                })
                .collect();
            if meaningful.len() == 1 {
                meaningful.pop().expect("one meaningful type")
            } else {
                SurfaceType::Union(meaningful)
            }
        }
        other => other,
    }
}

fn throwing_callee(
    env: &ThrowEnv<'_, '_, '_>,
    module: &Arc<LoadedModule>,
    bodies: &BodyMap,
    tokens: &[Token],
    bound: &BoundCall,
    def: &DefWithBody,
    args: &[ExprId],
) -> Option<ThrowShape> {
    let annotations = env.surface.decl_annotations(&bound.declaration)?;
    if !annotations.complete || !has_active_throw(env, &annotations) {
        return None;
    }
    matched_overload_shape(env, &bound.declaration, module, bodies, tokens, def, args)
}

fn has_active_throw(
    env: &ThrowEnv<'_, '_, '_>,
    annotations: &crate::analysis::sdk_surface::DeclAnnotations,
) -> bool {
    let compile_level = env
        .snapshot
        .project
        .sdk
        .compile
        .as_deref()
        .and_then(ApiVersion::parse)
        .or_else(|| {
            env.snapshot
                .sdk
                .compile_sdk_level()
                .map(|major| ApiVersion {
                    major,
                    minor: 0,
                    patch: 0,
                })
        });
    annotations.throws().any(|(block, entry)| {
        !ignored_401(entry)
            && annotations
                .entry_range(block, entry)
                .is_none_or(|range| compile_level.is_none_or(|level| range.contains(level)))
    })
}

fn ignored_401(entry: &crate::analysis::sdk_surface::AnnotationEntry) -> bool {
    let compact: String = entry
        .value
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .collect();
    let Some(code) = compact.strip_prefix("{BusinessError}") else {
        return false;
    };
    // The code is a whole token: `4010`/`4011` are distinct failures, not a
    // prefixed spelling of `401`.
    let digits = code.bytes().take_while(u8::is_ascii_digit).count();
    &code[..digits] == "401"
}

/// The error-handling shape of the overload this call site matches.
///
/// The reference picks the *matched* overload, not the merged group: an API
/// with both `f(callback)` and `f(): Promise<T>` overloads is asynchronous at
/// a zero-argument call and callback-handled at the callback call. Unknown,
/// malformed or ambiguous evidence proves no throw shape.
fn matched_overload_shape(
    env: &ThrowEnv<'_, '_, '_>,
    declaration: &SurfaceDecl,
    module: &Arc<LoadedModule>,
    bodies: &BodyMap,
    tokens: &[Token],
    def: &DefWithBody,
    args: &[ExprId],
) -> Option<ThrowShape> {
    let signatures = env.surface.call_signatures_of_decl(declaration)?;
    if !signatures.complete {
        return None;
    }
    let declarations = env.surface.call_signature_declarations(declaration);
    if declarations.len() != signatures.signatures.len() {
        return None;
    }
    let call = SignatureCall {
        declaration,
        tokens,
        def,
        args,
    };
    let matched: Vec<_> = signatures
        .signatures
        .iter()
        .enumerate()
        .filter_map(|(index, signature)| {
            call_matches_signature(env, bodies, module, &call, signature)
                .then_some((index, signature))
        })
        .collect();
    let minimum_parameters = matched
        .iter()
        .map(|(_, signature)| signature.parameters.len())
        .min()?;
    let mut shape = None;
    for (index, signature) in matched
        .into_iter()
        .filter(|(_, signature)| signature.parameters.len() == minimum_parameters)
    {
        let overload = &declarations[index];
        let annotations = env.surface.decl_annotations(overload)?;
        if !annotations.complete || !has_active_throw(env, &annotations) {
            continue;
        }
        let current = signature_throw_shape(env, declaration, signature)?;
        if shape.is_some_and(|shape| shape != current) {
            return None;
        }
        shape = Some(current);
    }
    shape
}

fn signature_throw_shape(
    env: &ThrowEnv<'_, '_, '_>,
    declaration: &SurfaceDecl,
    signature: &crate::analysis::sdk_surface::SurfaceSignature,
) -> Option<ThrowShape> {
    if signature.return_type.is_none()
        || signature.ret == SurfaceType::Missing
        || signature.parameters.iter().any(|parameter| {
            parameter_shape(env.surface, &declaration.module, &parameter.ty, 0)
                == ParameterShape::Unknown
        })
    {
        return None;
    }
    if signature_has_error_callback_parameter(env.surface, &declaration.module, signature) {
        Some(ThrowShape::CallbackHandled)
    } else if signature.result.is_wrapped() {
        Some(ThrowShape::Promise)
    } else {
        Some(ThrowShape::Synchronous)
    }
}

/// Whether `signature` can be called with `arg_count` arguments: every
/// non-optional parameter is supplied and no parameter beyond a rest one is.
fn arity_matches(
    signature: &crate::analysis::sdk_surface::SurfaceSignature,
    arg_count: usize,
) -> bool {
    let required = signature
        .parameters
        .iter()
        .filter(|parameter| !parameter.optional && !parameter.rest)
        .count();
    let rest = signature.parameters.iter().any(|parameter| parameter.rest);
    required <= arg_count && (rest || arg_count <= signature.parameters.len())
}

struct SignatureCall<'a> {
    declaration: &'a SurfaceDecl,
    tokens: &'a [Token],
    def: &'a DefWithBody,
    args: &'a [ExprId],
}

fn call_matches_signature(
    env: &ThrowEnv<'_, '_, '_>,
    bodies: &BodyMap,
    module: &Arc<LoadedModule>,
    call: &SignatureCall<'_>,
    signature: &crate::analysis::sdk_surface::SurfaceSignature,
) -> bool {
    if !arity_matches(signature, call.args.len()) {
        return false;
    }
    signature
        .parameters
        .iter()
        .zip(call.args)
        .all(|(parameter, argument)| {
            let function_argument =
                expression_is_function_like(env, bodies, module, call.tokens, call.def, *argument);
            let shape = parameter_shape(env.surface, &call.declaration.module, &parameter.ty, 0);
            let value_matches = literal_matches_parameter(call.def, *argument, &parameter.ty);
            match shape {
                ParameterShape::Callback => function_argument,
                ParameterShape::Ordinary => !function_argument && value_matches,
                ParameterShape::Unknown => false,
            }
        })
}

fn literal_matches_parameter(def: &DefWithBody, argument: ExprId, parameter: &SurfaceType) -> bool {
    let primitive = match def.body.exprs.get(argument.index()) {
        Some(Expr::Lit(Lit::Number(_))) => "number",
        Some(Expr::Lit(Lit::BigInt(_))) => "bigint",
        Some(Expr::Lit(Lit::Str(_))) => "string",
        Some(Expr::Lit(Lit::Bool(_))) => "boolean",
        _ => return true,
    };
    match parameter {
        SurfaceType::Name { path, args } if args.is_empty() && path.len() == 1 => {
            path[0] == primitive || path[0] == "object"
        }
        SurfaceType::Union(constituents) => constituents
            .iter()
            .any(|constituent| literal_matches_parameter(def, argument, constituent)),
        _ => true,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ParameterShape {
    Callback,
    Ordinary,
    Unknown,
}

fn parameter_shape(
    surface: &SdkSurface<'_, '_>,
    module: &Arc<LoadedModule>,
    ty: &SurfaceType,
    depth: usize,
) -> ParameterShape {
    if depth >= MAX_ALIAS_DEPTH {
        return ParameterShape::Unknown;
    }
    match ty {
        SurfaceType::Function { .. } => ParameterShape::Callback,
        SurfaceType::Name { path, .. } => {
            if path.len() == 1 && path.last().is_some_and(|name| is_intrinsic_type_name(name)) {
                return ParameterShape::Ordinary;
            }
            if let Some((aliased, aliased_in)) = type_alias(surface, module, &path.join("."), depth)
            {
                return parameter_shape(surface, &aliased_in, &aliased, depth + 1);
            }
            if surface.resolve_group_in(module, &path.join(".")).is_empty() {
                ParameterShape::Unknown
            } else {
                ParameterShape::Ordinary
            }
        }
        SurfaceType::Array(_)
        | SurfaceType::Tuple(_)
        | SurfaceType::Literal(_)
        | SurfaceType::Object(_) => ParameterShape::Ordinary,
        SurfaceType::Union(constituents) | SurfaceType::Intersection(constituents) => {
            let mut unknown = false;
            for constituent in constituents {
                match parameter_shape(surface, module, constituent, depth + 1) {
                    ParameterShape::Callback => return ParameterShape::Callback,
                    ParameterShape::Ordinary => {}
                    ParameterShape::Unknown => unknown = true,
                }
            }
            if unknown {
                ParameterShape::Unknown
            } else {
                ParameterShape::Ordinary
            }
        }
        SurfaceType::Parameter(_) | SurfaceType::Opaque(_) | SurfaceType::Missing => {
            ParameterShape::Unknown
        }
    }
}

fn signature_has_error_callback_parameter(
    surface: &SdkSurface<'_, '_>,
    module: &Arc<LoadedModule>,
    signature: &crate::analysis::sdk_surface::SurfaceSignature,
) -> bool {
    signature
        .parameters
        .iter()
        .any(|parameter| parameter_handles_callback_errors(surface, module, &parameter.ty, 0))
}

fn parameter_handles_callback_errors(
    surface: &SdkSurface<'_, '_>,
    module: &Arc<LoadedModule>,
    ty: &SurfaceType,
    depth: usize,
) -> bool {
    if depth >= MAX_ALIAS_DEPTH {
        return false;
    }
    match ty {
        SurfaceType::Function { parameters, .. } => {
            parameters.first().is_some_and(is_business_error_type)
        }
        SurfaceType::Name { path, .. } => type_alias(surface, module, &path.join("."), depth)
            .is_some_and(|(aliased, aliased_in)| {
                parameter_handles_callback_errors(surface, &aliased_in, &aliased, depth + 1)
            }),
        SurfaceType::Array(element) => {
            parameter_handles_callback_errors(surface, module, element, depth + 1)
        }
        SurfaceType::Tuple(elements) => elements
            .iter()
            .any(|element| parameter_handles_callback_errors(surface, module, element, depth + 1)),
        SurfaceType::Union(constituents) | SurfaceType::Intersection(constituents) => {
            constituents.iter().any(|constituent| {
                parameter_handles_callback_errors(surface, module, constituent, depth + 1)
            })
        }
        SurfaceType::Literal(_)
        | SurfaceType::Object(_)
        | SurfaceType::Parameter(_)
        | SurfaceType::Opaque(_)
        | SurfaceType::Missing => false,
    }
}

fn type_alias(
    surface: &SdkSurface<'_, '_>,
    module: &Arc<LoadedModule>,
    name: &str,
    depth: usize,
) -> Option<(SurfaceType, Arc<LoadedModule>)> {
    if depth >= MAX_ALIAS_DEPTH {
        return None;
    }
    let aliases: Vec<_> = surface
        .resolve_group_in(module, name)
        .into_iter()
        .filter(|declaration| declaration.kind == ItemKind::TypeAlias)
        .collect();
    let [alias] = aliases.as_slice() else {
        return None;
    };
    let ty = surface.value_type(alias);
    (ty != SurfaceType::Missing).then(|| (ty, alias.module.clone()))
}

fn is_business_error_type(ty: &SurfaceType) -> bool {
    matches!(
        ty,
        SurfaceType::Name { path, .. }
            if path.last().is_some_and(|name| {
                matches!(name.as_str(), "Error" | "BusinessError")
            })
    )
}

fn surface_callee(
    surface: &SdkSurface<'_, '_>,
    module: &Arc<LoadedModule>,
    tokens: &[Token],
    range: TextRange,
    end: usize,
) -> Option<SurfaceDecl> {
    let first = tokens.get(tokens.partition_point(|token| token.range.start() < range.start()))?;
    if first.kind != TokenKind::Ident {
        return None;
    }
    let text = module.document.text();
    let head = text.get(usize::from(first.range.start())..usize::from(first.range.end()))?;
    let at = first.range.start();
    if lookup_symbol(&module.scope, at, head, module.namespaces.namespace_at(at))
        .is_some_and(|symbol| symbol.kind != SymbolKind::Import)
    {
        return None;
    }
    surface
        .project_expression(module, text, tokens, end)?
        .declaration
}

fn nominal_member(
    snapshot: &AnalysisSnapshot,
    graph: &ModuleGraph<'_>,
    surface: &SdkSurface<'_, '_>,
    file: FileId,
    at: crate::text::TextPosition,
    name: &str,
) -> Option<SurfaceDecl> {
    let NominalAt::Declarations(types) = nominal_in_file_with_module_body(snapshot, file, at)?
    else {
        return None;
    };
    let mut result: Option<SurfaceDecl> = None;
    for site in types {
        let module = graph.load(&site.path)?;
        let owner = surface.declaration_at(&module, site.name_range)?;
        let member = surface.member_of(&owner, name)?.declaration;
        if let Some(found) = &result
            && (found.module.path != member.module.path || found.name_range != member.name_range)
        {
            return None;
        }
        result = Some(member);
    }
    result
}

/// Resolve a member on a local binding when the shared nominal query cannot
/// place its declared or initializer type. The body already records both facts,
/// so this fallback reads the annotation first and the initializer expression
/// second. A binding that may be reassigned is refused.
fn bound_member(
    env: &ThrowEnv<'_, '_, '_>,
    bodies: &BodyMap,
    module: &Arc<LoadedModule>,
    tokens: &[Token],
    def: &DefWithBody,
    receiver: ExprId,
    member: &str,
) -> Option<SurfaceDecl> {
    let (owner, ty) = bound_type(env, bodies, module, tokens, def, receiver)?;
    env.surface
        .member_of_type(&owner, &without_nullish(ty), member)
        .map(|member| member.declaration)
}

fn bound_type(
    env: &ThrowEnv<'_, '_, '_>,
    bodies: &BodyMap,
    module: &Arc<LoadedModule>,
    tokens: &[Token],
    def: &DefWithBody,
    receiver: ExprId,
) -> Option<(Arc<LoadedModule>, SurfaceType)> {
    let Expr::Name(receiver_name) = def.body.exprs.get(receiver.index())? else {
        return None;
    };
    let receiver_range = def.source_map.expr_range(receiver)?;
    let symbol = lookup_symbol(
        &module.scope,
        receiver_range.start(),
        receiver_name,
        module.namespaces.namespace_at(receiver_range.start()),
    )?;
    if !matches!(
        symbol.kind,
        SymbolKind::Let | SymbolKind::Const | SymbolKind::Var | SymbolKind::Parameter
    ) || binding_is_written(def, module, symbol.name_range)
    {
        return None;
    }
    let pattern = def
        .body
        .patterns
        .iter()
        .enumerate()
        .find_map(|(index, pattern)| {
            let Pat::Bind {
                name: Some(name), ..
            } = pattern
            else {
                return None;
            };
            (name.as_ref() == receiver_name.as_ref()
                && def
                    .source_map
                    .pat_range(PatId::from_index(index))
                    .is_some_and(|range| range.contains_range(symbol.name_range)))
            .then_some(PatId::from_index(index))
        })?;
    let declarator = def.body.exprs.iter().find_map(|expr| {
        let Expr::Decl { declarators, .. } = expr else {
            return None;
        };
        declarators
            .iter()
            .find(|declarator| declarator.pattern == pattern)
    });
    if let Some(type_ref) = declarator.and_then(|declarator| declarator.type_ref)
        && let Some(ty) = declared_type(env.surface, module, def, type_ref)
    {
        return Some((module.clone(), ty));
    }
    if let Some(Pat::Bind {
        ty: Some(type_ref), ..
    }) = def.body.patterns.get(pattern.index())
        && let Some(ty) = declared_type(env.surface, module, def, *type_ref)
    {
        return Some((module.clone(), ty));
    }
    let initializer = declarator.and_then(|declarator| declarator.initializer)?;
    expression_type(env, bodies, module, tokens, def, initializer)
}

fn expression_member(
    env: &ThrowEnv<'_, '_, '_>,
    bodies: &BodyMap,
    module: &Arc<LoadedModule>,
    tokens: &[Token],
    def: &DefWithBody,
    receiver: ExprId,
    member: &str,
) -> Option<SurfaceDecl> {
    let (owner, ty) = expression_type(env, bodies, module, tokens, def, receiver)?;
    env.surface
        .member_of_type(&owner, &without_nullish(ty), member)
        .map(|member| member.declaration)
}

fn expression_type(
    env: &ThrowEnv<'_, '_, '_>,
    bodies: &BodyMap,
    module: &Arc<LoadedModule>,
    tokens: &[Token],
    def: &DefWithBody,
    expression: ExprId,
) -> Option<(Arc<LoadedModule>, SurfaceType)> {
    match def.body.exprs.get(expression.index())? {
        Expr::Name(_) => bound_type(env, bodies, module, tokens, def, expression),
        Expr::This => {
            let range = def.source_map.expr_range(expression)?;
            let end = tokens
                .partition_point(|token| token.range.start() < range.end())
                .checked_sub(1)?;
            let projected =
                env.surface
                    .project_expression(module, module.document.text(), tokens, end)?;
            Some((module.clone(), without_nullish(projected.ty)))
        }
        Expr::Member {
            object,
            name: Some(field),
            ..
        } => {
            if matches!(def.body.exprs.get(object.index()), Some(Expr::This)) {
                return class_field_type(env, bodies, module, def, field);
            }
            let (owner, ty) = expression_type(env, bodies, module, tokens, def, *object)?;
            let member = env
                .surface
                .member_of_type(&owner, &without_nullish(ty), field)?;
            Some((
                member.declaration.module.clone(),
                without_nullish(member.ty),
            ))
        }
        Expr::Call { callee, args, .. } => call_result_type(
            env,
            bodies,
            module,
            tokens,
            def,
            CallSite {
                callee: *callee,
                args,
                awaited: false,
            },
        ),
        Expr::Unary {
            op: UnaryOp::Await,
            operand,
        } => match def.body.exprs.get(operand.index())? {
            Expr::Call { callee, args, .. } => call_result_type(
                env,
                bodies,
                module,
                tokens,
                def,
                CallSite {
                    callee: *callee,
                    args,
                    awaited: true,
                },
            ),
            _ => expression_type(env, bodies, module, tokens, def, *operand),
        },
        Expr::Assert {
            inner,
            ty: Some(type_ref),
        } => declared_type(env.surface, module, def, *type_ref)
            .map(|ty| (module.clone(), ty))
            .or_else(|| expression_type(env, bodies, module, tokens, def, *inner)),
        Expr::Paren(inner) | Expr::Assert { inner, ty: None } => {
            expression_type(env, bodies, module, tokens, def, *inner)
        }
        _ => None,
    }
}

fn class_field_type(
    env: &ThrowEnv<'_, '_, '_>,
    bodies: &BodyMap,
    module: &Arc<LoadedModule>,
    def: &DefWithBody,
    field: &str,
) -> Option<(Arc<LoadedModule>, SurfaceType)> {
    let class = def.owner.enclosing_class()?;
    let class_name = bodies.tree().get(class)?.name.as_deref()?;
    let type_ref = bodies.type_member_ref(class_name, field)?.type_ref;
    let module_def = bodies.module_def()?;
    declared_type(env.surface, module, module_def, type_ref).map(|ty| (module.clone(), ty))
}

fn call_result_type(
    env: &ThrowEnv<'_, '_, '_>,
    bodies: &BodyMap,
    module: &Arc<LoadedModule>,
    tokens: &[Token],
    def: &DefWithBody,
    call: CallSite<'_>,
) -> Option<(Arc<LoadedModule>, SurfaceType)> {
    let bound = bound_callee(env, module, bodies, tokens, def, call.callee)?;
    let signatures = env.surface.call_signatures_of_decl(&bound.declaration)?;
    let signatures_call = SignatureCall {
        declaration: &bound.declaration,
        tokens,
        def,
        args: call.args,
    };
    let matched: Vec<_> = signatures
        .signatures
        .iter()
        .filter(|signature| {
            call_matches_signature(env, bodies, module, &signatures_call, signature)
        })
        .collect();
    let first = *matched.first()?;
    if matched.iter().any(|signature| {
        signature.ret != first.ret || signature.result.is_wrapped() != call.awaited
    }) {
        return None;
    }
    Some((
        bound.declaration.module.clone(),
        without_nullish(first.ret.clone()),
    ))
}

fn expression_is_function_like(
    env: &ThrowEnv<'_, '_, '_>,
    bodies: &BodyMap,
    module: &Arc<LoadedModule>,
    tokens: &[Token],
    def: &DefWithBody,
    expression: ExprId,
) -> bool {
    match def.body.exprs.get(expression.index()) {
        Some(Expr::Arrow(_) | Expr::Function(_)) => true,
        Some(Expr::Name(_)) => bound_type(env, bodies, module, tokens, def, expression)
            .is_some_and(|(owner, ty)| {
                parameter_shape(env.surface, &owner, &ty, 0) == ParameterShape::Callback
            }),
        Some(Expr::Paren(inner) | Expr::Assert { inner, .. }) => {
            expression_is_function_like(env, bodies, module, tokens, def, *inner)
        }
        _ => false,
    }
}

fn declared_member(
    surface: &SdkSurface<'_, '_>,
    module: &Arc<LoadedModule>,
    def: &DefWithBody,
    type_ref: TypeRefId,
    member: &str,
) -> Option<SurfaceDecl> {
    let range = def.source_map.type_ref_range(type_ref)?;
    let text = module
        .document
        .text()
        .get(usize::from(range.start())..usize::from(range.end()))?;
    let ty = without_nullish(surface.type_from_text(text));
    surface
        .member_of_type(module, &ty, member)
        .map(|member| member.declaration)
}

fn declared_type(
    surface: &SdkSurface<'_, '_>,
    module: &Arc<LoadedModule>,
    def: &DefWithBody,
    type_ref: TypeRefId,
) -> Option<SurfaceType> {
    let range = def.source_map.type_ref_range(type_ref)?;
    let text = module
        .document
        .text()
        .get(usize::from(range.start())..usize::from(range.end()))?;
    let declared = without_nullish(surface.type_from_text(text));
    (declared != SurfaceType::Missing)
        .then_some(declared)
        .or_else(|| surface_type_from_ref(&def.body, type_ref).map(without_nullish))
}

fn surface_type_from_ref(body: &crate::analysis::body::Body, id: TypeRefId) -> Option<SurfaceType> {
    let ty = body.type_refs.get(id.index())?;
    let converted = match ty {
        TypeRef::Name(name) => SurfaceType::Name {
            path: name.split('.').map(str::to_owned).collect(),
            args: Vec::new(),
        },
        TypeRef::Generic { base, args } => SurfaceType::Name {
            path: base.split('.').map(str::to_owned).collect(),
            args: args
                .iter()
                .map(|arg| surface_type_from_ref(body, *arg))
                .collect::<Option<_>>()?,
        },
        TypeRef::Array(element) => {
            SurfaceType::Array(Box::new(surface_type_from_ref(body, *element)?))
        }
        TypeRef::Tuple { fields } => SurfaceType::Tuple(
            fields
                .iter()
                .map(|(field, _)| surface_type_from_ref(body, *field))
                .collect::<Option<_>>()?,
        ),
        TypeRef::Union(constituents) => {
            let constituents = constituents
                .iter()
                .map(|constituent| surface_type_from_ref(body, *constituent))
                .collect::<Option<Vec<_>>>()?
                .into_iter()
                .filter(|constituent| {
                    !matches!(
                        constituent,
                        SurfaceType::Name { path, args }
                            if args.is_empty()
                                && path.len() == 1
                                && matches!(path[0].as_str(), "null" | "undefined")
                    )
                })
                .collect();
            SurfaceType::Union(constituents)
        }
        TypeRef::Intersection(constituents) => SurfaceType::Intersection(
            constituents
                .iter()
                .map(|constituent| surface_type_from_ref(body, *constituent))
                .collect::<Option<_>>()?,
        ),
        TypeRef::Function { params, ret, .. } => SurfaceType::Function {
            parameters: params
                .iter()
                .map(|param| surface_type_from_ref(body, param.ty))
                .collect::<Option<_>>()?,
            ret: Box::new(surface_type_from_ref(body, *ret)?),
        },
        TypeRef::Object { props, .. } => SurfaceType::Object(
            props
                .iter()
                .map(|(name, ty, optional)| {
                    Some(SurfaceMemberShape {
                        name: name.as_deref()?.to_owned(),
                        ty: surface_type_from_ref(body, *ty)?,
                        optional: *optional,
                        method: false,
                    })
                })
                .collect::<Option<_>>()?,
        ),
        TypeRef::Literal(literal) => SurfaceType::Literal(format!("{literal:?}")),
        TypeRef::Unknown => return None,
    };
    Some(converted)
}

fn binding_is_written(def: &DefWithBody, module: &Arc<LoadedModule>, binding: TextRange) -> bool {
    def.body.exprs.iter().any(|expr| {
        let target = match expr {
            Expr::Assign { target, .. } => *target,
            Expr::Unary {
                op: UnaryOp::IncDec,
                operand,
            } => *operand,
            _ => return false,
        };
        let Expr::Name(name) = &def.body.exprs[target.index()] else {
            return false;
        };
        def.source_map
            .expr_range(target)
            .and_then(|range| {
                lookup_symbol(
                    &module.scope,
                    range.start(),
                    name,
                    module.namespaces.namespace_at(range.start()),
                )
            })
            .is_some_and(|symbol| symbol.name_range == binding)
    })
}
