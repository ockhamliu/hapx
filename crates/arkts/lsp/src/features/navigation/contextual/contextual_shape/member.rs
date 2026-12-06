use super::*;

pub(crate) enum SurfaceMemberChoice {
    Unique(Box<CallContextualKeyMember>),
    UniqueInline(Box<SurfaceMemberShape>),
    Multiple(Vec<CallContextualKeyMember>),
    NoProof,
}

pub(crate) fn unique_surface_member(
    semantics: &Semantics<'_, '_>,
    contexts: Vec<SurfaceContext>,
    name: &str,
) -> SurfaceMemberChoice {
    let mut candidates = Vec::new();
    let mut inline = Vec::new();
    for context in &contexts {
        collect_surface_member_candidates(
            semantics,
            context,
            name,
            0,
            &mut candidates,
            &mut inline,
        );
    }
    if candidates.is_empty() {
        let mut inline = inline.into_iter();
        let Some(found) = inline.next() else {
            return SurfaceMemberChoice::NoProof;
        };
        if inline.any(|candidate| candidate != found) {
            return SurfaceMemberChoice::NoProof;
        }
        return SurfaceMemberChoice::UniqueInline(Box::new(found));
    }
    let mut candidates = candidates.into_iter();
    let Some(found) = candidates.next() else {
        return SurfaceMemberChoice::NoProof;
    };
    while let Some(candidate) = candidates.next() {
        if candidate.member.declaration.module.path != found.member.declaration.module.path
            || candidate.member.declaration.name_range != found.member.declaration.name_range
            || candidate.member.ty != found.member.ty
        {
            let mut all = vec![found];
            all.push(candidate);
            all.extend(candidates);
            return SurfaceMemberChoice::Multiple(all);
        }
    }
    SurfaceMemberChoice::Unique(Box::new(found))
}

/// Every declaration of `name` the surface contexts prove, in constituent
/// order and deduplicated by declaration identity.
///
/// A key written against `A | B` (`margin({ top: 10 })` with
/// `Margin | Length | LocalizedMargin`) names the member of **every** body that
/// declares it, exactly as the reference answers: Definition lists the
/// candidates, it does not select one by the written value. Selection stays on
/// the rename axis (`unique_surface_member`). A context with a constituent this
/// layer cannot resolve answers nothing at all — a partial list would hide a
/// declaration the key may belong to.
pub(crate) fn definition_members(
    semantics: &Semantics<'_, '_>,
    contexts: Vec<SurfaceContext>,
    name: &str,
) -> Vec<(std::path::PathBuf, crate::text::TextRange)> {
    if contexts
        .iter()
        .any(|context| definition_composite_has_unresolved_branch(semantics, context, 0))
    {
        return Vec::new();
    }
    let mut members = Vec::new();
    for context in &contexts {
        collect_definition_members(semantics, context, name, &mut members, 0);
    }
    members
}

fn collect_definition_members(
    semantics: &Semantics<'_, '_>,
    context: &SurfaceContext,
    name: &str,
    out: &mut Vec<(std::path::PathBuf, crate::text::TextRange)>,
    depth: usize,
) {
    if depth >= GROUP_DEPTH {
        return;
    }
    match &context.ty {
        SurfaceType::Union(elements) | SurfaceType::Intersection(elements) => {
            for element in elements {
                collect_definition_members(
                    semantics,
                    &SurfaceContext {
                        module: context.module.clone(),
                        ty: element.clone(),
                    },
                    name,
                    out,
                    depth + 1,
                );
            }
        }
        _ => {
            let Some(member) =
                semantics
                    .surface()
                    .member_of_type(&context.module, &context.ty, name)
            else {
                return;
            };
            let declaration = member.declaration;
            if !out.iter().any(|(path, range)| {
                path == &declaration.module.path && range == &declaration.name_range
            }) {
                out.push((declaration.module.path.clone(), declaration.name_range));
            }
        }
    }
}

pub(super) fn definition_composite_has_unresolved_branch(
    semantics: &Semantics<'_, '_>,
    context: &SurfaceContext,
    depth: usize,
) -> bool {
    if depth >= GROUP_DEPTH {
        return true;
    }
    match &context.ty {
        SurfaceType::Union(elements) | SurfaceType::Intersection(elements) => {
            elements.iter().any(|element| {
                let nested = SurfaceContext {
                    module: context.module.clone(),
                    ty: element.clone(),
                };
                definition_composite_has_unresolved_branch(semantics, &nested, depth + 1)
                    || definition_branch_is_unresolved(semantics, &nested)
            })
        }
        _ => false,
    }
}

fn definition_branch_is_unresolved(
    semantics: &Semantics<'_, '_>,
    context: &SurfaceContext,
) -> bool {
    match &context.ty {
        SurfaceType::Name { path, .. } => {
            let name = path.join(".");
            !matches!(
                name.as_str(),
                "any"
                    | "unknown"
                    | "never"
                    | "void"
                    | "undefined"
                    | "null"
                    | "string"
                    | "number"
                    | "boolean"
                    | "bigint"
                    | "symbol"
                    | "object"
                    | "Object"
            ) && semantics
                .surface()
                .resolve_group_in(&context.module, &name)
                .is_empty()
        }
        SurfaceType::Opaque(_) | SurfaceType::Parameter(_) | SurfaceType::Missing => true,
        _ => false,
    }
}

pub(super) fn sdk_optional_alias_argument<'s>(
    semantics: &Semantics<'_, '_>,
    module: &Arc<LoadedModule>,
    ty: &'s SurfaceType,
) -> Option<&'s SurfaceType> {
    let SurfaceType::Name { path, args } = ty else {
        return None;
    };
    if path.as_slice() != ["Optional"] {
        return None;
    }
    let [argument] = args.as_slice() else {
        return None;
    };
    let declarations = semantics.surface().resolve_group_in(module, "Optional");
    let [declaration] = declarations.as_slice() else {
        return None;
    };
    let surface = semantics.surface();
    (declaration.kind == ItemKind::TypeAlias
        && semantics
            .snapshot
            .sdk
            .owns_declaration_file(&declaration.module.path)
        && is_canonical_optional_alias(&surface.value_type(declaration)))
    .then_some(argument)
}

fn is_canonical_optional_alias(ty: &SurfaceType) -> bool {
    let SurfaceType::Union(elements) = ty else {
        return false;
    };
    let [first, second] = elements.as_slice() else {
        return false;
    };
    let parameter = |ty: &SurfaceType| matches!(ty, SurfaceType::Parameter(name) if name == "T");
    let undefined = |ty: &SurfaceType| {
        matches!(
            ty,
            SurfaceType::Name { path, args }
                if path.as_slice() == ["undefined"] && args.is_empty()
        )
    };
    (parameter(first) && undefined(second)) || (undefined(first) && parameter(second))
}

/// Receiver unions require the accessed member on every constituent. A
/// contextual object literal instead picks the structured alternatives that
/// declare its key, so `Margin | Length | LocalizedMargin` can prove `left`
/// through `Margin` without pretending every primitive has a `left` member.
fn collect_surface_member_candidates(
    semantics: &Semantics<'_, '_>,
    context: &SurfaceContext,
    name: &str,
    depth: usize,
    out: &mut Vec<CallContextualKeyMember>,
    inline: &mut Vec<SurfaceMemberShape>,
) {
    if depth >= GROUP_DEPTH {
        return;
    }
    match &context.ty {
        SurfaceType::Union(elements) | SurfaceType::Intersection(elements) => {
            for element in elements {
                collect_surface_member_candidates(
                    semantics,
                    &SurfaceContext {
                        module: context.module.clone(),
                        ty: element.clone(),
                    },
                    name,
                    depth + 1,
                    out,
                    inline,
                );
            }
        }
        SurfaceType::Name { .. } => {
            let member = semantics
                .surface()
                .member_of_type(&context.module, &context.ty, name);
            if let Some(member) = member {
                out.push(CallContextualKeyMember {
                    owner: if member.qualifies_owner() {
                        context.ty.display()
                    } else {
                        String::new()
                    },
                    member,
                });
            }
        }
        SurfaceType::Object(members) => {
            if let Some(member) = members.iter().find(|member| member.name == name) {
                inline.push(member.clone());
            }
        }
        _ => {}
    }
}
