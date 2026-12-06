//! `no-non-ui-syntax` for statements in a component `build` or `@Builder`
//! body.
//!
//! `ace-server` accepts imported component structs and builder functions as
//! UI syntax. It rejects other imported calls in a build body. This rule
//! resolves each import through the shared module graph before reporting, so a
//! local component import stays silent while SDK component declarations such
//! as `MapComponent(...)` retain the reference report. An unresolved import
//! remains a report: it cannot prove UI syntax.

use std::collections::{BTreeSet, HashSet};

use crate::analysis::arkui::{ArkUiHir, ComponentDeclKind, ComponentMemberKind, UiChildKind};
use crate::analysis::diagnostics::{Diagnostic, DiagnosticCode, Severity};
use crate::analysis::item_tree::{ImportBinding, ImportedName, file_import_bindings};
use crate::analysis::module_graph::ModuleGraph;
use crate::analysis::scope::{Scope, lookup_symbol};
use crate::analysis::semantics::Semantics;
use crate::analysis::snapshot::AnalysisSnapshot;
use crate::analysis::symbol::{Namespace, SymbolKind};
use crate::base_db::FileId;
use crate::syntax::ast::ItemKind;
use crate::syntax::lexer::{TokenKind, lex};
use crate::syntax::{ParseConfig, ParseOutput};
use crate::text::{TextPosition, TextRange};

const MESSAGE: &str = "Only UI component syntax can be written here.";

pub fn diagnostics(
    snapshot: &AnalysisSnapshot,
    file_id: FileId,
    parsed: &ParseOutput,
    config: ParseConfig,
    scope: Option<&Scope>,
) -> Vec<Diagnostic> {
    let Some(scope) = scope else {
        return Vec::new();
    };
    let hir = snapshot.arkui_hir_of_output(parsed, config);
    diagnostics_with_hir(
        &hir,
        snapshot,
        file_id,
        parsed,
        &snapshot.semantics(),
        scope,
    )
}

/// Run the rule with the HIR and module graph already owned by the diagnostic
/// pipeline.
pub(crate) fn diagnostics_with_hir(
    hir: &crate::analysis::arkui::ArkUiHir,
    snapshot: &AnalysisSnapshot,
    file_id: FileId,
    parsed: &ParseOutput,
    semantics: &Semantics<'_, '_>,
    scope: &Scope,
) -> Vec<Diagnostic> {
    if !hir
        .components
        .iter()
        .any(|component| inside_build_context(hir, component.range))
    {
        return Vec::new();
    }
    let non_ui_imports = non_ui_import_names(snapshot, semantics.graph(), file_id, parsed);
    if non_ui_imports.is_empty() {
        return Vec::new();
    }
    let source = parsed.green.text();
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for component in &hir.components {
        if !inside_build_context(hir, component.range) {
            continue;
        }
        let Some(body) = &component.body else {
            continue;
        };
        for child in &body.children {
            match child.kind {
                UiChildKind::Expression => {
                    if let Some(call) =
                        first_non_ui_call(&child.text, child.range.start(), scope, &non_ui_imports)
                    {
                        let range = expression_call_range(call, &child.text, child.range.start());
                        let range = include_semicolon(range, &source);
                        if seen.insert(range) {
                            out.push(report(range));
                        }
                    }
                }
                UiChildKind::Statement => {
                    for call in fragment_non_ui_calls(
                        &child.text,
                        child.range.start(),
                        scope,
                        &non_ui_imports,
                    ) {
                        let call = include_semicolon(call, &source);
                        if seen.insert(call) {
                            out.push(report(call));
                        }
                    }
                }
                UiChildKind::Component | UiChildKind::Other => {}
            }
        }
    }
    out.sort_by_key(|diagnostic| diagnostic.range.start());
    out
}

fn report(range: TextRange) -> Diagnostic {
    Diagnostic::new(
        DiagnosticCode::ArkUiNoNonUISyntax,
        Severity::Error,
        range,
        MESSAGE,
    )
}

fn non_ui_import_names(
    snapshot: &AnalysisSnapshot,
    graph: &ModuleGraph<'_>,
    file_id: FileId,
    parsed: &ParseOutput,
) -> BTreeSet<String> {
    let Some(path) = snapshot.path(file_id) else {
        return BTreeSet::new();
    };
    let Some(from) = graph.load(&path) else {
        return BTreeSet::new();
    };
    file_import_bindings(&parsed.green)
        .into_iter()
        .filter_map(|binding| {
            let resolved = graph.resolve_binding(&from, &binding);
            let is_ui = resolved.as_ref().is_some_and(|target| {
                resolved_ui_declaration(snapshot, graph, &binding, target, 0)
            });
            (!is_ui).then_some(binding.binding)
        })
        .collect()
}

fn resolved_ui_declaration(
    snapshot: &AnalysisSnapshot,
    graph: &ModuleGraph<'_>,
    binding: &ImportBinding,
    resolved: &crate::analysis::module_graph::ResolvedDeclaration,
    depth: usize,
) -> bool {
    if resolved.module_target {
        if depth >= 8 {
            return false;
        }
        let Some(name) = binding_export_name(binding) else {
            return false;
        };
        return graph
            .resolve_export(&resolved.path, name)
            .is_some_and(|target| {
                resolved_ui_declaration(snapshot, graph, binding, &target, depth + 1)
            });
    }
    let Some(item) = resolved.file.tree.item_at_name(resolved.name_range) else {
        return false;
    };
    match item.kind {
        ItemKind::Struct => {
            !snapshot.sdk.owns_declaration_file(&resolved.path)
                || is_arkui_component_surface(binding, resolved)
        }
        ItemKind::Function => {
            let Some(text) = resolved
                .file
                .document
                .text()
                .get(usize::from(item.range.start())..usize::from(item.range.end()))
            else {
                return false;
            };
            text.contains("@Builder") || text.contains("@LocalBuilder")
        }
        _ => false,
    }
}

fn binding_export_name(binding: &ImportBinding) -> Option<&str> {
    match &binding.imported {
        ImportedName::Named { name, .. } => Some(name),
        ImportedName::Default => Some("default"),
        ImportedName::Namespace => None,
    }
}

fn is_arkui_component_surface(
    binding: &ImportBinding,
    resolved: &crate::analysis::module_graph::ResolvedDeclaration,
) -> bool {
    fn_names_arkui_module(&resolved.path)
        && (binding.specifier == "@kit.ArkUI" || binding.specifier.starts_with("@ohos.arkui."))
}

fn fn_names_arkui_module(path: &std::path::Path) -> bool {
    path.file_name()
        .and_then(std::ffi::OsStr::to_str)
        .is_some_and(|name| name.starts_with("@ohos.arkui."))
}

fn inside_build_context(hir: &ArkUiHir, range: TextRange) -> bool {
    hir.builder_defs
        .iter()
        .any(|def| def.decorator.name == "Builder" && def.range.contains_range(range))
        || hir.metadata.iter().any(|metadata| {
            metadata.kind == ComponentDeclKind::Struct
                && metadata.members.iter().any(|member| {
                    member.kind == ComponentMemberKind::Method
                        && member.name.as_deref() == Some("build")
                        && member.range.contains_range(range)
                })
        })
}

fn first_non_ui_call(
    expression: &str,
    base: TextPosition,
    scope: &Scope,
    non_ui_imports: &BTreeSet<String>,
) -> Option<TextRange> {
    let tokens: Vec<_> = lex(expression)
        .tokens
        .into_iter()
        .filter(|token| token.kind != TokenKind::Eof)
        .collect();
    call_from_tokens(&tokens, expression, base, scope, non_ui_imports)
}

fn fragment_non_ui_calls(
    fragment: &str,
    base: TextPosition,
    scope: &Scope,
    non_ui_imports: &BTreeSet<String>,
) -> Vec<TextRange> {
    let tokens: Vec<_> = lex(fragment)
        .tokens
        .into_iter()
        .filter(|token| token.kind != TokenKind::Eof)
        .collect();
    let mut out = Vec::new();
    let mut paren_depth = 0usize;
    for index in 0..tokens.len() {
        if paren_depth == 0
            && (index == 0 || tokens[index - 1].kind != TokenKind::Dot)
            && let Some(call) =
                call_from_tokens(&tokens[index..], fragment, base, scope, non_ui_imports)
        {
            out.push(call);
        }
        match tokens[index].kind {
            TokenKind::LParen => paren_depth += 1,
            TokenKind::RParen => paren_depth = paren_depth.saturating_sub(1),
            _ => {}
        }
    }
    out
}

fn call_from_tokens(
    tokens: &[crate::syntax::lexer::Token],
    source: &str,
    base: TextPosition,
    scope: &Scope,
    non_ui_imports: &BTreeSet<String>,
) -> Option<TextRange> {
    let callee = *tokens.first()?;
    if callee.kind != TokenKind::Ident {
        return None;
    }
    let name = &source[usize::from(callee.range.start())..usize::from(callee.range.end())];
    if !non_ui_imports.contains(name) {
        return None;
    }
    if lookup_symbol(scope, base + callee.range.start(), name, Namespace::Value)
        .is_none_or(|symbol| symbol.kind != SymbolKind::Import)
    {
        return None;
    }
    let open = tokens
        .iter()
        .position(|token| token.kind == TokenKind::LParen)?;
    let mut depth = 0usize;
    for token in tokens.iter().skip(open) {
        match token.kind {
            TokenKind::LParen => depth += 1,
            TokenKind::RParen => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(TextRange::new(
                        base + callee.range.start(),
                        base + token.range.end(),
                    ));
                }
            }
            _ => {}
        }
    }
    Some(TextRange::new(
        base + callee.range.start(),
        base + TextPosition::from(source.trim_end().len() as u32),
    ))
}

fn expression_call_range(call: TextRange, expression: &str, base: TextPosition) -> TextRange {
    let text_end = base + TextPosition::from(expression.trim_end_matches(';').len() as u32);
    if call.end() == text_end && expression.trim_end().ends_with(';') {
        TextRange::new(
            call.start(),
            base + TextPosition::from(expression.trim_end().len() as u32),
        )
    } else {
        call
    }
}

fn include_semicolon(range: TextRange, source: &str) -> TextRange {
    if source.as_bytes().get(usize::from(range.end())) == Some(&b';') {
        TextRange::new(range.start(), range.end() + TextPosition::from(1))
    } else {
        range
    }
}
