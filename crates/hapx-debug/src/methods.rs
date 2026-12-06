// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! The method registry: granularity, default plan and protocol parameters.
//!
//! Only methods with an adapter here are executed. A method the caller names
//! that has no adapter is **not** silently dropped and never becomes an empty
//! answer: it stays in the plan with status `unsupported` and is counted in the
//! coverage denominator.
//!
//! # Granularity is the method's real one
//!
//! `textDocument/hover` and friends are asked at a position; `documentSymbol`
//! and `textDocument/diagnostic` once per document (they take no position);
//! `workspace/symbol` once per session. The planner does not put every method
//! on every position.
//!
//! # Extra protocol parameters
//!
//! `--method textDocument/references?includeDeclaration=false` appends
//! allow-listed parameters. Each method declares its own parameter kinds; an
//! unknown key or a wrong JSON type is a usage error, so a CLI cannot overwrite
//! the frozen document or position. Unknown methods accept no parameters
//! (there is no schema to validate them against) and are still recorded as
//! unsupported.

use std::collections::BTreeMap;

use anyhow::{Context as _, Result, bail};
use serde_json::{Value, json};

use crate::coords::ProtocolPosition;

/// How often a method is asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Granularity {
    Position,
    Range,
    Document,
    Workspace,
}

impl Granularity {
    pub fn as_str(self) -> &'static str {
        match self {
            Granularity::Position => "position",
            Granularity::Range => "range",
            Granularity::Document => "document",
            Granularity::Workspace => "workspace",
        }
    }
}

/// The kind of one allow-listed protocol parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParamKind {
    Bool,
    /// An integer in `min..=max`.
    Integer {
        min: i64,
        max: i64,
    },
    String,
}

/// One method with an adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MethodSpec {
    pub name: &'static str,
    pub granularity: Granularity,
    /// Top-level `--method` query keys this method accepts.
    pub params: &'static [(&'static str, ParamKind)],
}

/// The default plan: four position methods plus document and workspace
/// coverage. The list is versioned through [`PLAN_VERSION`](crate::plan::PLAN_VERSION).
pub const DEFAULT_METHODS: &[&str] = &[
    "textDocument/hover",
    "textDocument/definition",
    "textDocument/references",
    "textDocument/completion",
    "textDocument/documentSymbol",
    "textDocument/diagnostic",
    "workspace/symbol",
];

/// The position methods of the default plan.
pub const POSITION_METHODS: &[&str] = &[
    "textDocument/hover",
    "textDocument/definition",
    "textDocument/references",
    "textDocument/completion",
];

const METHODS: &[MethodSpec] = &[
    MethodSpec {
        name: "textDocument/hover",
        granularity: Granularity::Position,
        params: &[],
    },
    MethodSpec {
        name: "textDocument/definition",
        granularity: Granularity::Position,
        params: &[],
    },
    MethodSpec {
        name: "textDocument/references",
        granularity: Granularity::Position,
        params: &[("includeDeclaration", ParamKind::Bool)],
    },
    MethodSpec {
        name: "textDocument/completion",
        granularity: Granularity::Position,
        params: &[
            ("triggerKind", ParamKind::Integer { min: 1, max: 3 }),
            ("triggerCharacter", ParamKind::String),
        ],
    },
    MethodSpec {
        name: "textDocument/codeAction",
        granularity: Granularity::Range,
        params: &[("triggerKind", ParamKind::Integer { min: 1, max: 2 })],
    },
    MethodSpec {
        name: "textDocument/documentSymbol",
        granularity: Granularity::Document,
        params: &[],
    },
    MethodSpec {
        name: "textDocument/diagnostic",
        granularity: Granularity::Document,
        params: &[
            ("identifier", ParamKind::String),
            ("previousResultId", ParamKind::String),
        ],
    },
    MethodSpec {
        name: "workspace/symbol",
        granularity: Granularity::Workspace,
        params: &[("query", ParamKind::String)],
    },
];

/// Look up an adapter by exact method name.
pub fn spec(name: &str) -> Option<&'static MethodSpec> {
    METHODS.iter().find(|spec| spec.name == name)
}

/// Whether the method has an adapter.
pub fn is_supported(name: &str) -> bool {
    spec(name).is_some()
}

/// The default method list.
pub fn defaults() -> Vec<MethodRequest> {
    DEFAULT_METHODS
        .iter()
        .map(|name| parse_method(name).expect("a default method parses"))
        .collect()
}

/// One `--method` value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MethodRequest {
    /// The method plus its query, as given.
    pub raw: String,
    /// The protocol method name (before `?`).
    pub method: String,
    /// The adapter, or `None` for an unsupported method.
    pub spec: Option<&'static MethodSpec>,
    /// Allow-listed query parameters, parsed to JSON values.
    pub params: BTreeMap<String, Value>,
}

impl MethodRequest {
    pub fn granularity(&self) -> Option<Granularity> {
        self.spec.map(|spec| spec.granularity)
    }

    /// The unsupported reason, if here is one.
    pub fn unsupported_reason(&self) -> Option<String> {
        self.spec
            .is_none()
            .then(|| format!("no adapter for method {}", self.method))
    }
}

/// Parse one `--method` value, validating its query against the adapter.
pub fn parse_method(raw: &str) -> Result<MethodRequest> {
    let (method, query) = match raw.split_once('?') {
        Some((method, query)) => (method, Some(query)),
        None => (raw, None),
    };
    if method.is_empty() {
        bail!("--method must name a protocol method (for example textDocument/hover)");
    }
    let spec = spec(method);
    let mut params = BTreeMap::new();
    if let Some(query) = query {
        if spec.is_none() {
            bail!(
                "--method {method} has no adapter, so its parameters {query:?} cannot be validated"
            );
        }
        for pair in query.split('&').filter(|pair| !pair.is_empty()) {
            let Some((key, value)) = pair.split_once('=') else {
                bail!("--method parameter {pair:?} is not key=value");
            };
            if params.contains_key(key) {
                bail!("--method parameter {key:?} is repeated");
            }
            let spec = spec.expect("checked above");
            let Some((_, kind)) = spec.params.iter().find(|(name, _)| *name == key) else {
                bail!(
                    "--method {} does not accept parameter {key:?}; allowed: {}",
                    spec.name,
                    allowed_keys(spec)
                );
            };
            params.insert(key.to_owned(), parse_kind(key, *kind, value)?);
        }
    }
    Ok(MethodRequest {
        raw: raw.to_owned(),
        method: method.to_owned(),
        spec,
        params,
    })
}

fn allowed_keys(spec: &MethodSpec) -> String {
    if spec.params.is_empty() {
        "none".to_owned()
    } else {
        spec.params
            .iter()
            .map(|(name, _)| *name)
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn parse_kind(key: &str, kind: ParamKind, value: &str) -> Result<Value> {
    match kind {
        ParamKind::Bool => match value {
            "true" => Ok(Value::Bool(true)),
            "false" => Ok(Value::Bool(false)),
            _ => bail!("--method parameter {key} must be true or false, got {value:?}"),
        },
        ParamKind::Integer { min, max } => {
            let parsed = value.parse::<i64>().map_err(|_| {
                anyhow::anyhow!("--method parameter {key} must be an integer, got {value:?}")
            })?;
            if parsed < min || parsed > max {
                bail!("--method parameter {key} must be in {min}..={max}, got {parsed}");
            }
            Ok(json!(parsed))
        }
        ParamKind::String => Ok(Value::String(value.to_owned())),
    }
}

/// Build the exact protocol `params` for one case.
///
/// `uri` is the document URI for position and document methods. A workspace
/// method ignores it. The returned object is the complete frozen parameter
/// value; there is no later overlay that could change the file or position.
pub fn build_params(
    request: &MethodRequest,
    uri: &str,
    position: Option<ProtocolPosition>,
) -> Result<Value> {
    let Some(spec) = request.spec else {
        return Ok(Value::Object(Default::default()));
    };
    match spec.granularity {
        Granularity::Position => {
            let position =
                position.ok_or_else(|| anyhow::anyhow!("method {} needs a position", spec.name))?;
            let mut params = json!({
                "textDocument": { "uri": uri },
                "position": { "line": position.line, "character": position.character },
            });
            if spec.name == "textDocument/completion" {
                // A context is part of the frozen parameters even when the
                // caller supplied no trigger: triggerKind 1 (invoked).
                params["context"] = json!({ "triggerKind": 1 });
            }
            if spec.name == "textDocument/references" {
                // LSP requires the references context object; omitting it is a
                // real protocol error, not a shorter form of the request.
                params["context"] = json!({ "includeDeclaration": true });
            }
            apply_extra(&mut params, spec, &request.params)?;
            Ok(params)
        }
        Granularity::Range => {
            bail!(
                "method {} is range-granular and needs build_range_params",
                spec.name
            );
        }
        Granularity::Document => {
            let mut params = json!({ "textDocument": { "uri": uri } });
            apply_extra(&mut params, spec, &request.params)?;
            Ok(params)
        }
        Granularity::Workspace => {
            let mut params = json!({ "query": "" });
            apply_extra(&mut params, spec, &request.params)?;
            Ok(params)
        }
    }
}

/// Build the exact protocol `params` for a range method.
pub fn build_range_params(
    request: &MethodRequest,
    uri: &str,
    start: ProtocolPosition,
    end: ProtocolPosition,
) -> Result<Value> {
    let Some(spec) = request.spec else {
        return Ok(Value::Object(Default::default()));
    };
    if spec.granularity != Granularity::Range {
        bail!("method {} is not range-granular", spec.name);
    }
    let mut params = json!({
        "textDocument": { "uri": uri },
        "range": {
            "start": { "line": start.line, "character": start.character },
            "end": { "line": end.line, "character": end.character },
        },
        "context": { "diagnostics": [], "triggerKind": 1 },
    });
    apply_extra(&mut params, spec, &request.params)?;
    Ok(params)
}

/// The exact `textDocument/diagnostic` request parameters used by a code-action
/// preface. A preface is a supporting request, not a planned case.
pub fn diagnostic_params(uri: &str) -> Value {
    json!({ "textDocument": { "uri": uri } })
}

/// Put the items of a diagnostic preface into a frozen range method's
/// `context.diagnostics` slot.
///
/// Only `textDocument/codeAction` has that slot; the frozen parameters keep
/// their range and trigger, and the injection is recorded with the case so the
/// context that was actually sent is auditable.
pub fn inject_code_action_diagnostics(params: &mut Value, diagnostics: Vec<Value>) -> Result<()> {
    let context = params
        .get_mut("context")
        .and_then(Value::as_object_mut)
        .context("a code-action request has a context object")?;
    context.insert("diagnostics".to_owned(), Value::Array(diagnostics));
    Ok(())
}

/// Fold allow-listed query parameters into their protocol location.
fn apply_extra(
    params: &mut Value,
    spec: &MethodSpec,
    extra: &BTreeMap<String, Value>,
) -> Result<()> {
    for (key, value) in extra {
        match spec.name {
            "textDocument/references" => {
                let context = params
                    .as_object_mut()
                    .expect("references params are an object")
                    .entry("context")
                    .or_insert_with(|| json!({ "includeDeclaration": true }));
                context[key] = value.clone();
            }
            "textDocument/completion" => {
                let context = params
                    .as_object_mut()
                    .expect("completion params are an object")
                    .entry("context")
                    .or_insert_with(|| json!({ "triggerKind": 1 }));
                context[key] = value.clone();
            }
            "textDocument/codeAction" => {
                let context = params
                    .as_object_mut()
                    .expect("codeAction params are an object")
                    .entry("context")
                    .or_insert_with(|| json!({ "diagnostics": [], "triggerKind": 1 }));
                context[key] = value.clone();
            }
            "textDocument/diagnostic" | "workspace/symbol" => {
                params[key] = value.clone();
            }
            _ => bail!("method {} has no parameter slot for {key}", spec.name),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_default_method_has_an_adapter_and_the_expected_granularity() {
        let requests = defaults();
        assert_eq!(requests.len(), DEFAULT_METHODS.len());
        for request in &requests {
            assert!(request.spec.is_some(), "{}", request.method);
        }
        assert_eq!(
            spec("textDocument/hover").unwrap().granularity,
            Granularity::Position
        );
        assert_eq!(
            spec("textDocument/documentSymbol").unwrap().granularity,
            Granularity::Document
        );
        assert_eq!(
            spec("workspace/symbol").unwrap().granularity,
            Granularity::Workspace
        );
        assert!(spec("textDocument/rename").is_none());
    }

    #[test]
    fn an_unknown_method_is_unsupported_and_keeps_its_name() {
        let request = parse_method("textDocument/rename").unwrap();
        assert_eq!(request.method, "textDocument/rename");
        assert!(request.spec.is_none());
        assert_eq!(
            request.unsupported_reason().as_deref(),
            Some("no adapter for method textDocument/rename")
        );
    }

    #[test]
    fn allow_listed_parameters_parse_and_unknown_ones_are_usage_errors() {
        let references = parse_method("textDocument/references?includeDeclaration=false").unwrap();
        assert_eq!(
            references.params.get("includeDeclaration"),
            Some(&json!(false))
        );

        let completion =
            parse_method("textDocument/completion?triggerKind=2&triggerCharacter=%23").unwrap();
        assert_eq!(completion.params.get("triggerKind"), Some(&json!(2)));
        assert_eq!(
            completion.params.get("triggerCharacter"),
            Some(&json!("%23"))
        );

        for (raw, needle) in [
            (
                "textDocument/hover?includeDeclaration=true",
                "does not accept",
            ),
            (
                "textDocument/references?includeDeclaration=maybe",
                "true or false",
            ),
            ("textDocument/completion?triggerKind=9", "1..=3"),
            (
                "textDocument/references?includeDeclaration=true&includeDeclaration=false",
                "repeated",
            ),
            ("textDocument/references?", "empty query is accepted"),
            ("textDocument/rename?x=1", "has no adapter"),
        ] {
            let result = parse_method(raw);
            if needle == "empty query is accepted" {
                assert!(result.is_ok(), "an empty query is harmless: {raw}");
                continue;
            }
            let error = result.unwrap_err();
            assert!(format!("{error:#}").contains(needle), "{raw}: {error:#}");
        }
    }

    #[test]
    fn params_are_built_with_the_frozen_uri_and_position() {
        let hover = parse_method("textDocument/hover").unwrap();
        let params = build_params(
            &hover,
            "file:///p/a.ets",
            Some(ProtocolPosition {
                line: 2,
                character: 3,
            }),
        )
        .unwrap();
        assert_eq!(
            params,
            json!({
                "textDocument": { "uri": "file:///p/a.ets" },
                "position": { "line": 2, "character": 3 },
            })
        );

        let references = parse_method("textDocument/references?includeDeclaration=false").unwrap();
        let params = build_params(
            &references,
            "file:///p/a.ets",
            Some(ProtocolPosition {
                line: 0,
                character: 0,
            }),
        )
        .unwrap();
        assert_eq!(params["context"]["includeDeclaration"], json!(false));

        let references_default = parse_method("textDocument/references").unwrap();
        let params = build_params(
            &references_default,
            "file:///p/a.ets",
            Some(ProtocolPosition {
                line: 0,
                character: 0,
            }),
        )
        .unwrap();
        assert_eq!(params["context"], json!({ "includeDeclaration": true }));
        assert!(params.get("includeDeclaration").is_none());

        let completion = parse_method("textDocument/completion").unwrap();
        let params = build_params(
            &completion,
            "file:///p/a.ets",
            Some(ProtocolPosition {
                line: 0,
                character: 0,
            }),
        )
        .unwrap();
        assert_eq!(params["context"], json!({ "triggerKind": 1 }));

        let symbol = parse_method("workspace/symbol").unwrap();
        let params = build_params(&symbol, "ignored", None).unwrap();
        assert_eq!(params, json!({ "query": "" }));
    }

    #[test]
    fn diagnostic_preface_params_and_injection_are_explicit() {
        assert_eq!(
            diagnostic_params("file:///p/a.ets"),
            json!({ "textDocument": { "uri": "file:///p/a.ets" } })
        );
        let action = parse_method("textDocument/codeAction").unwrap();
        let mut params = build_range_params(
            &action,
            "file:///p/a.ets",
            ProtocolPosition {
                line: 1,
                character: 0,
            },
            ProtocolPosition {
                line: 1,
                character: 4,
            },
        )
        .unwrap();
        let items = vec![json!({
            "range": {
                "start": { "line": 1, "character": 0 },
                "end": { "line": 1, "character": 4 },
            },
            "message": "mock diagnostic",
            "code": "mock",
        })];
        inject_code_action_diagnostics(&mut params, items.clone()).unwrap();
        assert_eq!(params["context"]["diagnostics"], json!(items));
        assert_eq!(params["context"]["triggerKind"], json!(1));
        let mut hover = build_params(
            &parse_method("textDocument/hover").unwrap(),
            "file:///p/a.ets",
            Some(ProtocolPosition {
                line: 0,
                character: 0,
            }),
        )
        .unwrap();
        assert!(inject_code_action_diagnostics(&mut hover, Vec::new()).is_err());
    }

    #[test]
    fn position_methods_need_a_position_and_document_methods_do_not() {
        let hover = parse_method("textDocument/hover").unwrap();
        assert!(build_params(&hover, "file:///p/a.ets", None).is_err());
        let document = parse_method("textDocument/documentSymbol").unwrap();
        assert_eq!(
            build_params(&document, "file:///p/a.ets", None).unwrap(),
            json!({ "textDocument": { "uri": "file:///p/a.ets" } })
        );
    }
}
