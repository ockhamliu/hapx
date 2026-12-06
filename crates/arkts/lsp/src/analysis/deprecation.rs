//! SDK `@deprecated` diagnostics at resolved use sites (reference `tsCheck`
//! 6387).
//!
//! This stage reads the same structured annotation facts as hover. It never
//! scans JSDoc independently and never reports a project-local declaration.

use crate::analysis::body::{Body, Expr, ExprId, Lit};
use crate::analysis::diagnostics::{Diagnostic, DiagnosticCode, Severity};
use crate::analysis::sdk_surface::{
    AnnotationBlock, AnnotationEntry, AnnotationKind, ApiVersion, SdkSurface, SurfaceDecl,
    SurfaceSignature, SurfaceType, VersionRange,
};
use crate::text::TextRange;

pub(crate) fn diagnostic_for_call(
    surface: &SdkSurface<'_, '_>,
    declarations: &[SurfaceDecl],
    compile: ApiVersion,
    range: TextRange,
    qualified_name: &str,
    body: &Body,
    args: &[ExprId],
) -> Option<Diagnostic> {
    diagnostic_for_impl(
        surface,
        declarations,
        compile,
        range,
        qualified_name,
        args.len(),
        Some((body, args)),
    )
}

pub(crate) fn diagnostic_for_arity(
    surface: &SdkSurface<'_, '_>,
    declarations: &[SurfaceDecl],
    compile: ApiVersion,
    range: TextRange,
    qualified_name: &str,
    arg_count: usize,
) -> Option<Diagnostic> {
    diagnostic_for_impl(
        surface,
        declarations,
        compile,
        range,
        qualified_name,
        arg_count,
        None,
    )
}

fn diagnostic_for_impl(
    surface: &SdkSurface<'_, '_>,
    declarations: &[SurfaceDecl],
    compile: ApiVersion,
    range: TextRange,
    qualified_name: &str,
    arg_count: usize,
    arguments: Option<(&Body, &[ExprId])>,
) -> Option<Diagnostic> {
    let matched = matched_signatures(surface, declarations, arg_count, arguments)?;
    if matched.is_empty() {
        return None;
    }
    let mut signature = None;
    for (declaration, rendered) in matched {
        deprecated_at(surface, &declaration, compile)?;
        if signature.is_none() {
            signature = Some(strip_declared_name(
                &rendered.label,
                declaration.name.as_deref(),
            ));
        }
    }
    let signature = signature?;
    Some(Diagnostic::new(
        DiagnosticCode::SdkDeprecated,
        Severity::Information,
        range,
        format!("The signature '{signature}' of '{qualified_name}' is deprecated."),
    ))
}

pub(crate) fn diagnostic_for_read(
    surface: &SdkSurface<'_, '_>,
    declarations: &[SurfaceDecl],
    compile: ApiVersion,
    range: TextRange,
    qualified_name: &str,
) -> Option<Diagnostic> {
    if declarations.len() != 1 {
        return None;
    }
    let declaration = declarations.first()?;
    deprecated_at(surface, declaration, compile)?;
    let signatures = surface.call_signatures_of_decl(declaration);
    let signature = signatures
        .as_ref()
        .and_then(|signatures| {
            (signatures.complete && signatures.signatures.len() == 1)
                .then(|| &signatures.signatures[0])
        })
        .map(|signature| strip_declared_name(&signature.label, declaration.name.as_deref()))
        .unwrap_or_else(|| declaration.headline.trim().to_owned());
    Some(Diagnostic::new(
        DiagnosticCode::SdkDeprecated,
        Severity::Information,
        range,
        format!("The signature '{signature}' of '{qualified_name}' is deprecated."),
    ))
}

fn deprecated_at(
    surface: &SdkSurface<'_, '_>,
    declaration: &SurfaceDecl,
    compile: ApiVersion,
) -> Option<()> {
    let annotations = surface.decl_annotations(declaration)?;
    if !annotations.complete {
        return None;
    }
    let block_index = annotations.block_at(compile)?;
    let block = annotations.blocks.get(block_index)?;
    let entries: Vec<_> = block
        .entries
        .iter()
        .filter(|entry| entry.kind == AnnotationKind::Deprecated)
        .collect();
    if entries.is_empty() {
        return None;
    }
    let mut active = false;
    for entry in entries {
        let range = deprecated_range(entry, block)?;
        active |= range.contains(compile);
    }
    active.then_some(())
}

fn deprecated_range(entry: &AnnotationEntry, block: &AnnotationBlock) -> Option<VersionRange> {
    let value = entry.value.trim();
    let lowered = value.to_ascii_lowercase();
    if let Some(rest) = lowered.strip_prefix("since") {
        let raw = value.get(value.len() - rest.len()..)?.trim_start();
        let version = raw
            .split(|character: char| !character.is_ascii_digit() && character != '.')
            .find(|part| !part.is_empty())?;
        return ApiVersion::parse(version).map(VersionRange::from);
    }
    if !value.is_empty()
        && value
            .chars()
            .all(|character| character.is_ascii_digit() || character == '.')
    {
        return ApiVersion::parse(value).map(VersionRange::from);
    }
    entry.range_in(block)
}

fn matched_signatures(
    surface: &SdkSurface<'_, '_>,
    declarations: &[SurfaceDecl],
    arg_count: usize,
    arguments: Option<(&Body, &[ExprId])>,
) -> Option<Vec<(SurfaceDecl, SurfaceSignature)>> {
    let mut selected = Vec::new();
    for declaration in declarations {
        let signatures = surface.call_signatures_of_decl(declaration)?;
        let signature_declarations = surface.call_signature_declarations(declaration);
        if !signatures.complete || signatures.signatures.len() != signature_declarations.len() {
            return None;
        }
        for (signature, declaration) in signatures
            .signatures
            .iter()
            .zip(signature_declarations.iter())
        {
            if signature_accepts(signature, arg_count, arguments)
                && !selected
                    .iter()
                    .any(|(found, _): &(SurfaceDecl, SurfaceSignature)| {
                        found.module.path == declaration.module.path
                            && found.name_range == declaration.name_range
                    })
            {
                selected.push((declaration.clone(), signature.clone()));
            }
        }
    }
    Some(selected)
}

fn signature_accepts(
    signature: &SurfaceSignature,
    arg_count: usize,
    arguments: Option<(&Body, &[ExprId])>,
) -> bool {
    let required = signature
        .parameters
        .iter()
        .filter(|parameter| !parameter.optional && !parameter.rest)
        .count();
    let rest = signature.parameters.iter().any(|parameter| parameter.rest);
    if required > arg_count || (!rest && arg_count > signature.parameters.len()) {
        return false;
    }
    match arguments {
        Some((body, args)) => signature
            .parameters
            .iter()
            .zip(args)
            .all(|(parameter, argument)| {
                body.exprs
                    .get(argument.index())
                    .is_some_and(|argument| literal_type_accepts(&parameter.ty, argument))
            }),
        None => signature
            .parameters
            .iter()
            .all(|parameter| !type_has_literal(&parameter.ty)),
    }
}

fn literal_type_accepts(ty: &SurfaceType, argument: &Expr) -> bool {
    match ty {
        SurfaceType::Literal(expected) => match argument {
            Expr::Lit(Lit::Str(value)) => {
                unquote(expected).is_some_and(|expected| expected == value.as_ref())
            }
            Expr::Lit(Lit::Bool(value)) => expected == if *value { "true" } else { "false" },
            Expr::Lit(Lit::Null) => expected == "null",
            _ => false,
        },
        SurfaceType::Union(options) => options
            .iter()
            .any(|option| literal_type_accepts(option, argument)),
        _ => true,
    }
}

fn unquote(value: &str) -> Option<&str> {
    let bytes = value.as_bytes();
    (bytes.len() >= 2 && matches!(bytes[0], b'\'' | b'"') && bytes.last() == Some(&bytes[0]))
        .then(|| &value[1..value.len() - 1])
}

fn type_has_literal(ty: &SurfaceType) -> bool {
    match ty {
        SurfaceType::Literal(_) => true,
        SurfaceType::Union(options) => options.iter().any(type_has_literal),
        _ => false,
    }
}

fn strip_declared_name(mut label: &str, name: Option<&str>) -> String {
    if let Some(name) = name
        && let Some(rest) = label.strip_prefix(name)
    {
        label = rest;
    }
    label.to_owned()
}
