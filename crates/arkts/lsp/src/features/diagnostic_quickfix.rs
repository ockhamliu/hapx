// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Reference `etsLint` quick-fix payloads that ride on a diagnostic's `data`.
//!
//! `ace-server` does not wait for `textDocument/codeAction` to publish the
//! fixes for its lint rules: every `etsLint` diagnostic whose rule has a fix
//! carries the actions in `data`, as a plain array of LSP code actions. The
//! shape is the protocol's own (`title`, `kind`, `diagnostics`, `edit.changes`),
//! not a DevEco-private field, so a client can apply the edit without a second
//! round trip. This module is the projection of that fact for the rules the
//! server publishes: the fix is built from the same document syntax and the
//! same SDK value table the rule used, and attached in [`super::diagnostics`].
//!
//! No rule is detected from its message: the owning [`DiagnosticCode`] selects
//! the builder, and a rule with no published fix keeps `data` absent.
//!
//! [`DiagnosticCode`]: crate::analysis::diagnostics::DiagnosticCode

use lsp_types::{Diagnostic as LspDiagnostic, Range, Uri};
use serde_json::{Map, Value, json};

use crate::analysis::diagnostics::{Diagnostic, DiagnosticCode};
use crate::resources::ConsistentResources;
use crate::syntax::tree::{child_nodes, first_significant_token, unquote_string};
use crate::syntax::{GreenNode, ParseOutput, SyntaxKind};
use crate::text::{Document, TextPosition, TextRange};

use super::code_action::enclosing_call_end;
use super::lsp_projection::to_lsp_range;

/// Attach the reference quick-fix payload for `internal` to `lsp`.
///
/// The action's embedded diagnostic is the same value without `data`, exactly
/// as the reference serializes it. Rules with no action leave `data` absent;
/// the reference does not publish an empty array.
pub(crate) fn attach_ets_lint_data(
    uri: &str,
    doc: &Document,
    parsed: &ParseOutput,
    resources: &ConsistentResources,
    internal: &Diagnostic,
    lsp: &mut LspDiagnostic,
) {
    let Ok(uri) = uri.parse::<Uri>() else {
        return;
    };
    let mut base = lsp.clone();
    base.data = None;
    let actions = match internal.code {
        DiagnosticCode::SdkExceptionUnhandled => {
            exception_actions(ExceptionKind::Sync, doc, parsed, &base, &uri, internal)
        }
        DiagnosticCode::SdkAsyncExceptionUnhandled => {
            exception_actions(ExceptionKind::Async, doc, parsed, &base, &uri, internal)
        }
        DiagnosticCode::ArkUiColorConsistent => {
            resource_actions(doc, resources, &base, &uri, internal, "sys.color")
        }
        DiagnosticCode::ArkUiVpAndPxSize | DiagnosticCode::ArkUiVpSize => {
            resource_actions(doc, resources, &base, &uri, internal, "sys.float")
        }
        DiagnosticCode::ArkUiNoNonUISyntax => {
            remove_action("Remove the non UI syntax", &base, &uri)
        }
        DiagnosticCode::ArkUiDisallowDecoratorInEntry => {
            remove_action("Remove the decorator", &base, &uri)
        }
        _ => return,
    };
    if actions.is_empty() {
        return;
    }
    lsp.data = Some(Value::Array(actions));
}

#[derive(Clone, Copy)]
enum ExceptionKind {
    Sync,
    Async,
}

fn exception_actions(
    kind: ExceptionKind,
    doc: &Document,
    parsed: &ParseOutput,
    diagnostic: &LspDiagnostic,
    uri: &Uri,
    internal: &Diagnostic,
) -> Vec<Value> {
    let text = doc.text();
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut actions = Vec::new();
    let at = internal.range.start();
    match kind {
        ExceptionKind::Sync => {
            if let Some(statement) = enclosing_statement(&parsed.green, at) {
                let start = usize::from(statement.start());
                if let Some(raw) = text.get(start..usize::from(statement.end())) {
                    let content = raw.trim_end();
                    let Ok(end) = (start + content.len()).try_into() else {
                        return actions;
                    };
                    actions.push(action(
                        "Wrap with try/catch",
                        diagnostic,
                        uri,
                        to_lsp_range(doc, TextRange::new(statement.start(), end)),
                        format!(
                            "try {{{eol}                {content}{eol}              }} catch (error) {{{eol}                // TODO: Implement error handling.{eol}              }}"
                        ),
                    ));
                }
            }
        }
        ExceptionKind::Async => {
            if let Some(call_end) = enclosing_call_end(&parsed.green, at) {
                actions.push(action(
                    "Add catch Block",
                    diagnostic,
                    uri,
                    to_lsp_range(doc, TextRange::new(call_end, call_end)),
                    format!(
                        ".catch(() => {{{eol}                // TODO: Implement error handling.{eol}              }})"
                    ),
                ));
            }
        }
    }
    if let Some(start) = enclosing_named_function_start(&parsed.green, text, at) {
        actions.push(action(
            "Add @throws Tag",
            diagnostic,
            uri,
            to_lsp_range(doc, TextRange::new(start, start)),
            "/**\n              * @throws \n              */\n",
        ));
    }
    actions
}

fn resource_actions(
    doc: &Document,
    resources: &ConsistentResources,
    diagnostic: &LspDiagnostic,
    uri: &Uri,
    internal: &Diagnostic,
    family: &str,
) -> Vec<Value> {
    let text = doc.text();
    let Some(raw) =
        text.get(usize::from(internal.range.start())..usize::from(internal.range.end()))
    else {
        return Vec::new();
    };
    let value = unquote_string(raw);
    resources
        .resolve_all(&value)
        .into_iter()
        .map(|name| {
            let replacement = format!("$r('{family}.{name}')");
            action(
                format!("change {value} to {replacement}"),
                diagnostic,
                uri,
                diagnostic.range,
                replacement,
            )
        })
        .collect()
}

fn remove_action(title: &str, diagnostic: &LspDiagnostic, uri: &Uri) -> Vec<Value> {
    vec![action(title, diagnostic, uri, diagnostic.range, "")]
}

fn action(
    title: impl Into<String>,
    diagnostic: &LspDiagnostic,
    uri: &Uri,
    range: Range,
    new_text: impl Into<String>,
) -> Value {
    let mut changes = Map::new();
    changes.insert(
        uri.as_str().to_owned(),
        json!([{ "range": range, "newText": new_text.into() }]),
    );
    json!({
        "title": title.into(),
        "kind": "quickfix",
        "diagnostics": [diagnostic],
        "edit": { "changes": changes },
    })
}

/// The nearest statement directly in a statement list (block, function body or
/// source file).
///
/// The reference wraps the whole statement that contains the throwing call — a
/// `let` initializer, a `return`, an `if` condition — not only a bare call
/// expression. A statement nested in another statement is not a wrap candidate:
/// wrapping the outer statement already contains the call.
fn enclosing_statement(root: &GreenNode, at: TextPosition) -> Option<TextRange> {
    let mut node = root.clone();
    let mut offset = TextPosition::default();
    let mut found = None;
    loop {
        let Some((child, start, range)) =
            child_nodes(&crate::syntax::tree::children_with_ranges(&node, offset))
                .into_iter()
                .find(|(_, _, range)| range.contains(at))
        else {
            return found;
        };
        if (child.kind().is_statement() || child.kind() == SyntaxKind::VariableDeclaration)
            && matches!(
                node.kind(),
                SyntaxKind::BlockStatement
                    | SyntaxKind::SourceFile
                    | SyntaxKind::FunctionDeclaration
            )
        {
            let (_, first) = first_significant_token(&child, start)?;
            found = Some(TextRange::new(first.start(), range.end()));
        }
        offset = start;
        node = child;
    }
}

/// The start of the nearest enclosing named function declaration.
///
/// The reference offers its `@throws` fix only for a declaration it can
/// annotate: a callback inside a function is a different function node, so an
/// arrow or function expression stops the search. The end of the walk is the
/// declaration's first token, which is where the reference inserts the tag.
fn enclosing_named_function_start(
    root: &GreenNode,
    text: &str,
    at: TextPosition,
) -> Option<TextPosition> {
    let mut node = root.clone();
    let mut offset = TextPosition::default();
    let mut declaration = None;
    loop {
        let Some((child, start, range)) =
            child_nodes(&crate::syntax::tree::children_with_ranges(&node, offset))
                .into_iter()
                .find(|(_, _, range)| range.contains(at))
        else {
            return declaration;
        };
        match child.kind() {
            SyntaxKind::ArrowFunctionExpression | SyntaxKind::FunctionExpression => return None,
            SyntaxKind::FunctionDeclaration => {
                declaration = named_function_start(&child, start, range, text);
            }
            _ => {}
        }
        offset = start;
        node = child;
    }
}

fn named_function_start(
    node: &GreenNode,
    offset: TextPosition,
    range: TextRange,
    text: &str,
) -> Option<TextPosition> {
    let (_, first) = first_significant_token(node, offset)?;
    let start = first.start();
    let prefix = text.get(usize::from(start)..usize::from(range.end()))?;
    let parameters = prefix.find('(')?;
    if prefix[..parameters].trim_end().ends_with("function") {
        return None;
    }
    Some(start)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use serde_json::Value;

    use super::*;
    use crate::analysis::diagnostics::Severity;
    use crate::features::diagnostics::to_lsp_diagnostic;
    use crate::resources::parse_consistent_resources;
    use crate::syntax::parse;

    fn attach(
        source: &str,
        code: DiagnosticCode,
        range: TextRange,
        resources: &ConsistentResources,
    ) -> Option<Value> {
        let document = Document::new("file:///workspace/project/page.ets", 1, source);
        let parsed = parse(source);
        let internal = Diagnostic::new(code, Severity::Warning, range, "message".to_owned());
        let mut lsp = to_lsp_diagnostic(&document, &internal);
        attach_ets_lint_data(
            document.uri(),
            &document,
            &parsed,
            resources,
            &internal,
            &mut lsp,
        );
        lsp.data
    }

    fn table() -> ConsistentResources {
        parse_consistent_resources(
            "id:1, '#F1F3F5' 'slider_track'\n\
             id:2, '#F1F3F5' 'slider_track_contrary'\n\
             id:3, '#F1F3F5' 'slider_track'\n\
             id:4, '8vp' 'card_radius'\n",
            Path::new("/sdk/resources.txt"),
            "digest",
        )
    }

    #[test]
    fn every_table_entry_becomes_one_action_in_table_order() {
        let source = "Text('#F1F3F5')";
        let data = attach(
            source,
            DiagnosticCode::ArkUiColorConsistent,
            TextRange::new(5u32.into(), 14u32.into()),
            &table(),
        )
        .expect("the rule publishes its fixes");
        let actions = data.as_array().expect("an array of actions");
        let titles: Vec<_> = actions
            .iter()
            .map(|action| action["title"].as_str().unwrap())
            .collect();
        assert_eq!(
            titles,
            [
                "change #F1F3F5 to $r('sys.color.slider_track')",
                "change #F1F3F5 to $r('sys.color.slider_track_contrary')",
                "change #F1F3F5 to $r('sys.color.slider_track')",
            ],
            "the fix list is the table projection, duplicates included"
        );
        assert_eq!(
            actions[0]["edit"]["changes"]["file:///workspace/project/page.ets"][0]["newText"],
            "$r('sys.color.slider_track')"
        );
        assert_eq!(actions[0]["kind"], "quickfix");
        assert_eq!(
            actions[0]["diagnostics"][0]["code"],
            "colorConsistentWarning"
        );
        assert!(
            actions[0]["diagnostics"][0].get("data").is_none(),
            "the embedded diagnostic does not carry its own fix payload"
        );
    }

    #[test]
    fn a_call_in_a_method_gets_the_wrap_and_the_throws_tag() {
        let source = "class Page {\n  run() {\n    this.foo();\n  }\n}\n";
        let data = attach(
            source,
            DiagnosticCode::SdkExceptionUnhandled,
            TextRange::new(30u32.into(), 33u32.into()),
            &table(),
        )
        .expect("the rule publishes its fixes");
        let actions = data.as_array().expect("an array of actions");
        assert_eq!(actions.len(), 2);
        assert_eq!(actions[0]["title"], "Wrap with try/catch");
        assert!(
            actions[0]["edit"]["changes"]["file:///workspace/project/page.ets"][0]["newText"]
                .as_str()
                .unwrap()
                .contains("// TODO: Implement error handling."),
            "the reference continuation is a TODO marker, not a rethrow"
        );
        assert_eq!(actions[1]["title"], "Add @throws Tag");
        assert_eq!(
            actions[1]["edit"]["changes"]["file:///workspace/project/page.ets"][0]["range"],
            serde_json::json!({
                "start": {"line": 1, "character": 2},
                "end": {"line": 1, "character": 2}
            })
        );
    }

    #[test]
    fn a_callback_gets_wrap_without_a_throws_tag() {
        let source = "const run = () => {\n  this.foo();\n};\n";
        let data = attach(
            source,
            DiagnosticCode::SdkExceptionUnhandled,
            TextRange::new(25u32.into(), 28u32.into()),
            &table(),
        )
        .expect("the rule publishes its fixes");
        let actions = data.as_array().expect("an array of actions");
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0]["title"], "Wrap with try/catch");
    }

    #[test]
    fn a_field_initializer_publishes_no_action_and_the_tag_stays_absent() {
        let source = "struct Page {\n  value: number = this.foo();\n}\n";
        assert!(
            attach(
                source,
                DiagnosticCode::SdkExceptionUnhandled,
                TextRange::new(31u32.into(), 34u32.into()),
                &table(),
            )
            .is_none(),
            "there is no statement to wrap and no function to annotate"
        );
    }

    #[test]
    fn the_remove_fixes_delete_the_diagnostic_span() {
        for (code, title) in [
            (
                DiagnosticCode::ArkUiNoNonUISyntax,
                "Remove the non UI syntax",
            ),
            (
                DiagnosticCode::ArkUiDisallowDecoratorInEntry,
                "Remove the decorator",
            ),
        ] {
            let source = "Text('x')";
            let data = attach(
                source,
                code,
                TextRange::new(0u32.into(), 4u32.into()),
                &table(),
            )
            .expect("the rule publishes its fix");
            let actions = data.as_array().expect("an array of actions");
            assert_eq!(actions.len(), 1);
            assert_eq!(actions[0]["title"], title);
            assert_eq!(
                actions[0]["edit"]["changes"]["file:///workspace/project/page.ets"][0]["newText"],
                ""
            );
        }
    }
}
