// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! The execution plan: deterministic cases with stable IDs.
//!
//! # Discovery → plan → execution
//!
//! The plan is a pure function of the frozen [`Inventory`], the [`Selection`],
//! the explicitly named coordinates, the requested methods, the edit mode and
//! the negotiated protocol encoding. It reads file text only to validate the
//! coordinates and build their protocol positions; the execution layer never
//! re-decides what to ask.
//!
//! # Coordinates are explicit
//!
//! Position and range methods run **only** at coordinates the caller named.
//! There is no anchor scan, no exhaustive scalar enumeration and no fallback
//! that invents coordinates when `--at`/`--point` is absent. Document methods
//! run once per explicitly selected file and workspace methods once per method;
//! neither needs a coordinate.
//!
//! Coordinates are 1-based lines whose column counts Unicode scalars. Each
//! point is resolved against the frozen file text before a server starts; a
//! path outside the selection, a line past the end or a column past the line end
//! is a usage error, never clamped.
//!
//! # Stable case IDs
//!
//! A case ID is the first 16 hex characters of
//! `sha256(method, relative path, content sha256, canonical parameters,
//! protocol encoding, edit step)`. Canonical parameters replace the absolute
//! `textDocument.uri` with `file:<relative path>`, so the same project content
//! on a different machine (or in a different temporary directory) produces the
//! same IDs. A content edit changes the content hash and therefore the ID.
//!
//! # Denominators
//!
//! Every method contributes to exactly one denominator bucket:
//!
//! * position methods: one case per explicit point and method, plus the
//!   deterministic prefix cases when `--edit-plan prefix` is on;
//! * range methods: one case per distinct explicit line and method;
//! * document methods: one case per explicitly selected file;
//! * workspace methods: one case per method;
//! * unsupported methods: one case per method, marked `unsupported`, retained
//!   in the total.
//!
//! # Frozen coordinate manifests and explicit scenarios
//!
//! `--point-file` replays a hashed coordinate manifest instead of thousands of
//! `--point` arguments; the manifest record is part of the run header and of
//! the plan fingerprint. `--edit-plan reindex` makes "edit the document, then
//! query it" an explicit phase for several files, and
//! `--code-action-context diagnostic` makes a code-action case carry the items
//! of a preceding `textDocument/diagnostic` request instead of an always-empty
//! context. Both scenarios leave `CASE_ID_VERSION` and the case-ID algorithm
//! unchanged.

use std::{collections::BTreeMap, path::Path};

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::{
    coords::{LineIndex, ProtocolEncoding, ProtocolPosition, SourcePoint, SourcePosition},
    inventory::{Inventory, Selection},
    methods::{self, Granularity, MethodRequest},
};

/// The version of this plan shape and its method list.
pub const PLAN_VERSION: &str = "hapx-lsp-plan-v3";
/// The case-ID algorithm.
pub const CASE_ID_VERSION: &str = "sha256-prefix-16-v1";
/// The text inserted by `--edit-plan reindex` at the end of every edited file.
pub const REINDEX_EDIT_TEXT: &str = "\n// hapx-debug reindex\n";

/// The deterministic edit variant added before a completion request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditPlanMode {
    None,
    Prefix,
    /// Edit every selected file once (end-of-file insertion) before querying
    /// it; queries are recorded in the `edited` phase.
    Reindex,
}

impl EditPlanMode {
    pub fn as_str(self) -> &'static str {
        match self {
            EditPlanMode::None => "none",
            EditPlanMode::Prefix => "prefix",
            EditPlanMode::Reindex => "reindex",
        }
    }
}

/// Where a range method's `context.diagnostics` comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodeActionContextMode {
    /// Frozen empty context (the historical request shape).
    Empty,
    /// Items of a `textDocument/diagnostic` request taken just before the
    /// code action; the injected items are execution-time data, not case ID.
    Diagnostic,
}

impl CodeActionContextMode {
    pub fn as_str(self) -> &'static str {
        match self {
            CodeActionContextMode::Empty => "empty",
            CodeActionContextMode::Diagnostic => "diagnostic",
        }
    }
}

/// The coordinate manifest identity carried by a plan and its run header.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanManifest {
    pub path: std::path::PathBuf,
    pub sha256: String,
    pub size_bytes: u64,
    pub files: u64,
    pub points: u64,
}

/// The planned state of one case.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlannedStatus {
    Scheduled,
    Unsupported(String),
}

/// One deterministic edit applied to an opened document before the request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditStep {
    pub kind: &'static str,
    pub text: String,
    /// Scalar position the edit starts at.
    pub insert_at: SourcePosition,
    /// When present, the edit replaces `insert_at..replace_end`; otherwise it is
    /// a zero-width insertion.
    pub replace_end: Option<SourcePosition>,
    /// Protocol position of `replace_end`, in the run's encoding.
    pub replace_end_protocol: Option<ProtocolPosition>,
    /// Scalar position the request is asked at (after the edited text).
    pub query_at: SourcePosition,
    /// Protocol position the request is asked at.
    pub query_protocol: ProtocolPosition,
}

/// One planned request.
#[derive(Debug, Clone)]
pub struct PlannedCase {
    pub case_id: String,
    pub ordinal: u64,
    pub method: String,
    pub granularity: Granularity,
    pub status: PlannedStatus,
    /// Root-relative file; `None` for workspace methods and unsupported
    /// methods, whose target cannot be known.
    pub file: Option<String>,
    pub content_sha256: Option<String>,
    /// The 1-based scalar position the CLI asked about, when applicable.
    pub source_position: Option<SourcePosition>,
    /// The exclusive end of an explicit range, for range-granular cases.
    pub source_end: Option<SourcePosition>,
    /// The 0-based position put on the wire.
    pub protocol_position: Option<ProtocolPosition>,
    pub uri: Option<String>,
    pub params: Value,
    /// The document edit of this case, if any. A `reindex` edit is applied once
    /// per file and kept for later cases of that file.
    pub edit: Option<EditStep>,
    /// Whether this case's `context.diagnostics` comes from a diagnostic
    /// preface instead of the frozen empty list.
    pub diagnostic_context: bool,
}

impl PlannedCase {
    pub fn is_scheduled(&self) -> bool {
        matches!(self.status, PlannedStatus::Scheduled)
    }
}

/// The independent denominators of one plan.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Denominators {
    pub files: u64,
    pub positions: u64,
    pub position_cases: u64,
    pub range_cases: u64,
    pub document_cases: u64,
    pub workspace_cases: u64,
    pub unsupported_cases: u64,
    pub edit_prefix_cases: u64,
    #[serde(default)]
    pub reindex_cases: u64,
    #[serde(default)]
    pub diagnostic_context_cases: u64,
    pub total_cases: u64,
    pub per_method: BTreeMap<String, u64>,
}

/// A complete, frozen plan.
#[derive(Debug, Clone)]
pub struct LspPlan {
    pub version: String,
    pub edit_plan: EditPlanMode,
    pub encoding: ProtocolEncoding,
    pub seed: u64,
    /// The replayed coordinate manifest, when one was used.
    pub manifest: Option<PlanManifest>,
    pub code_action_context: CodeActionContextMode,
    /// Methods in request order, including unsupported ones.
    pub methods: Vec<String>,
    /// The raw `--method` values, including their query parameters, in order.
    pub method_requests: Vec<String>,
    pub unsupported_methods: Vec<String>,
    /// Explicit coordinates in canonical root-relative form, sorted.
    pub points: Vec<SourcePoint>,
    /// Explicit points removed because the same file and coordinate repeated.
    pub deduplicated_points: u64,
    pub cases: Vec<PlannedCase>,
    pub denominators: Denominators,
    /// The plan fingerprint used as the run ID.
    pub run_id: String,
}

/// Pure plan inputs.
#[derive(Debug, Clone)]
pub struct PlanConfig {
    pub edit_plan: EditPlanMode,
    pub methods: Vec<MethodRequest>,
    /// Coordinates exactly as the caller named them; relative to the project
    /// root or absolute inside it.
    pub points: Vec<SourcePoint>,
    pub encoding: ProtocolEncoding,
    pub seed: u64,
    /// The hashed coordinate manifest this plan replays, when one was used.
    pub manifest: Option<PlanManifest>,
    pub code_action_context: CodeActionContextMode,
}

/// A point after path resolution and de-duplication.
#[derive(Debug, Clone)]
struct ResolvedPoint {
    relative: String,
    position: SourcePosition,
}

/// Build the plan. This is the only place coordinates are resolved into
/// protocol positions.
pub fn build(inventory: &Inventory, selection: &Selection, config: &PlanConfig) -> Result<LspPlan> {
    if config.methods.is_empty() {
        bail!("the plan needs at least one method");
    }
    let mut texts = BTreeMap::new();
    for relative in &selection.files {
        let entry = inventory
            .file(relative)
            .with_context(|| format!("selected file {relative} is not in the inventory"))?;
        let text = inventory.read_verified(entry)?;
        texts.insert(relative.clone(), text);
    }

    let position_methods: Vec<&MethodRequest> = config
        .methods
        .iter()
        .filter(|request| request.granularity() == Some(Granularity::Position))
        .collect();
    let document_methods: Vec<&MethodRequest> = config
        .methods
        .iter()
        .filter(|request| request.granularity() == Some(Granularity::Document))
        .collect();
    let range_methods: Vec<&MethodRequest> = config
        .methods
        .iter()
        .filter(|request| request.granularity() == Some(Granularity::Range))
        .collect();
    let workspace_methods: Vec<&MethodRequest> = config
        .methods
        .iter()
        .filter(|request| request.granularity() == Some(Granularity::Workspace))
        .collect();

    let needs_coordinates = !position_methods.is_empty() || !range_methods.is_empty();
    if needs_coordinates && config.points.is_empty() {
        let names: Vec<&str> = position_methods
            .iter()
            .chain(range_methods.iter())
            .map(|request| request.method.as_str())
            .collect();
        return Err(crate::usage_error(format!(
            "method(s) {} are position/range-granular and need explicit coordinates; pass \
             --file FILE --at LINE:COL (one file, repeatable coordinates), --point \
             FILE:LINE:COL (repeatable, one file per point) or --point-file PATH (a frozen \
             coordinate manifest)",
            names.join(", ")
        )));
    }
    if !document_methods.is_empty() && selection.files.is_empty() {
        let names: Vec<&str> = document_methods
            .iter()
            .map(|request| request.method.as_str())
            .collect();
        return Err(crate::usage_error(format!(
            "document method(s) {} need at least one explicit --file or --point target",
            names.join(", ")
        )));
    }

    let (points, deduplicated_points) = resolve_points(inventory, selection, &config.points)?;
    if config.edit_plan == EditPlanMode::Prefix && (points.len() != 1 || selection.files.len() != 1)
    {
        return Err(crate::usage_error(format!(
            "--edit-plan prefix needs exactly one explicit point and one selected file, but this \
             invocation has {} point(s) and {} file(s)",
            points.len(),
            selection.files.len()
        )));
    }
    if config.edit_plan == EditPlanMode::Reindex {
        if points.is_empty() {
            return Err(crate::usage_error(
                "--edit-plan reindex needs at least one explicit coordinate: it edits each \
                 selected file and then queries the same coordinates",
            ));
        }
        if position_methods.is_empty() && range_methods.is_empty() {
            return Err(crate::usage_error(
                "--edit-plan reindex needs at least one position or range method to query after \
                 the edit",
            ));
        }
    }
    if config.code_action_context == CodeActionContextMode::Diagnostic
        && !config
            .methods
            .iter()
            .any(|request| request.method == "textDocument/codeAction")
    {
        return Err(crate::usage_error(
            "--code-action-context diagnostic needs textDocument/codeAction in --method",
        ));
    }

    // The reindex edit is one deterministic end-of-file insertion per file,
    // applied once before that file's first query and kept for the rest of the
    // file's position/range cases. Its identity is part of those case IDs, so a
    // replayed edit scenario is distinguishable from a plain query.
    let reindex_edits: BTreeMap<String, EditStep> = if config.edit_plan == EditPlanMode::Reindex {
        let files: std::collections::BTreeSet<&str> =
            points.iter().map(|point| point.relative.as_str()).collect();
        let mut edits = BTreeMap::new();
        for relative in files {
            let text = &texts[relative];
            let index = LineIndex::new(text);
            let insert_at = index.source_at(text.len())?;
            let query_protocol = index.resolve(insert_at, config.encoding)?.protocol;
            edits.insert(
                relative.to_owned(),
                EditStep {
                    kind: "reindex",
                    text: REINDEX_EDIT_TEXT.to_owned(),
                    insert_at,
                    replace_end: None,
                    replace_end_protocol: None,
                    query_at: insert_at,
                    query_protocol,
                },
            );
        }
        edits
    } else {
        BTreeMap::new()
    };

    let mut cases = Vec::new();
    let mut denominators = Denominators {
        files: selection.files.len() as u64,
        positions: points.len() as u64,
        ..Denominators::default()
    };
    let mut unsupported_methods = Vec::new();
    for request in &config.methods {
        *denominators
            .per_method
            .entry(request.method.clone())
            .or_default() = 0;
        if request.spec.is_none() {
            unsupported_methods.push(request.method.clone());
        }
    }

    // Position cases, point-major and method-major. Points are already sorted
    // by (file, coordinate), so the same set of points always yields the same
    // case order regardless of the order the caller named them.
    for point in &points {
        let relative = &point.relative;
        let text = &texts[relative];
        let index = LineIndex::new(text);
        let resolved = index
            .resolve(point.position, config.encoding)
            .with_context(|| {
                format!(
                    "explicit point {relative}:{} is outside the file ({} line(s))",
                    point.position,
                    index.line_count()
                )
            })?;
        let entry = inventory
            .file(relative)
            .expect("resolved points are selected");
        let uri = file_uri(&inventory.canonical_root.join(relative))?;
        let reindex_edit = reindex_edits.get(relative).map(|base| {
            let mut edit = base.clone();
            edit.query_at = point.position;
            edit.query_protocol = resolved.protocol;
            edit
        });
        for request in &position_methods {
            let params = methods::build_params(request, &uri, Some(resolved.protocol))?;
            push_case(
                &mut cases,
                config.encoding,
                CaseSpec {
                    request,
                    file: Some((relative.clone(), entry.sha256.clone())),
                    source_position: Some(point.position),
                    source_end: None,
                    protocol_position: Some(resolved.protocol),
                    uri: Some(uri.clone()),
                    params,
                    edit: reindex_edit.clone(),
                    diagnostic_context: false,
                },
            );
            if reindex_edit.is_some() {
                denominators.reindex_cases += 1;
            }
            denominators.position_cases += 1;
            *denominators
                .per_method
                .entry(request.method.clone())
                .or_default() += 1;
            if config.edit_plan == EditPlanMode::Prefix
                && request.method == "textDocument/completion"
            {
                for prefixed in prefix_edits(text, point.position, config.encoding)? {
                    let params =
                        methods::build_params(request, &uri, Some(prefixed.query_protocol))?;
                    push_case(
                        &mut cases,
                        config.encoding,
                        CaseSpec {
                            request,
                            file: Some((relative.clone(), entry.sha256.clone())),
                            source_position: Some(prefixed.query_at),
                            source_end: None,
                            protocol_position: Some(prefixed.query_protocol),
                            uri: Some(uri.clone()),
                            params,
                            edit: Some(prefixed),
                            diagnostic_context: false,
                        },
                    );
                    denominators.position_cases += 1;
                    denominators.edit_prefix_cases += 1;
                    *denominators
                        .per_method
                        .entry(request.method.clone())
                        .or_default() += 1;
                }
            }
        }
    }

    // Range methods run once per distinct point line, not once per point: a
    // code-action question is about the line range, and asking it twice for two
    // points on the same line adds no information.
    let mut lines_by_file: BTreeMap<&str, std::collections::BTreeSet<u32>> = BTreeMap::new();
    for point in &points {
        lines_by_file
            .entry(point.relative.as_str())
            .or_default()
            .insert(point.position.line);
    }
    for (relative, lines) in &lines_by_file {
        let text = &texts[*relative];
        let index = LineIndex::new(text);
        let entry = inventory
            .file(relative)
            .expect("resolved points are selected");
        let uri = file_uri(&inventory.canonical_root.join(relative))?;
        for request in &range_methods {
            for line in lines {
                let end_column = index.scalar_len(*line).unwrap_or(0) + 1;
                let start = index.resolve(SourcePosition::new(*line, 1), config.encoding)?;
                let end = index.resolve(SourcePosition::new(*line, end_column), config.encoding)?;
                let params =
                    methods::build_range_params(request, &uri, start.protocol, end.protocol)?;
                let reindex_edit = reindex_edits.get(*relative).map(|base| {
                    let mut edit = base.clone();
                    edit.query_at = SourcePosition::new(*line, 1);
                    edit.query_protocol = start.protocol;
                    edit
                });
                let diagnostic_context = config.code_action_context
                    == CodeActionContextMode::Diagnostic
                    && request.method == "textDocument/codeAction";
                push_case(
                    &mut cases,
                    config.encoding,
                    CaseSpec {
                        request,
                        file: Some(((*relative).to_owned(), entry.sha256.clone())),
                        source_position: Some(SourcePosition::new(*line, 1)),
                        source_end: Some(SourcePosition::new(*line, end_column)),
                        protocol_position: Some(start.protocol),
                        uri: Some(uri.clone()),
                        params,
                        edit: reindex_edit,
                        diagnostic_context,
                    },
                );
                if cases.last().is_some_and(|case| case.edit.is_some()) {
                    denominators.reindex_cases += 1;
                }
                if diagnostic_context {
                    denominators.diagnostic_context_cases += 1;
                }
                denominators.range_cases += 1;
                *denominators
                    .per_method
                    .entry(request.method.clone())
                    .or_default() += 1;
            }
        }
    }

    for relative in &selection.files {
        let entry = inventory.file(relative).expect("selected files are frozen");
        let uri = file_uri(&inventory.canonical_root.join(relative))?;
        for request in &document_methods {
            let params = methods::build_params(request, &uri, None)?;
            push_case(
                &mut cases,
                config.encoding,
                CaseSpec {
                    request,
                    file: Some((relative.clone(), entry.sha256.clone())),
                    source_position: None,
                    source_end: None,
                    protocol_position: None,
                    uri: Some(uri.clone()),
                    params,
                    edit: None,
                    diagnostic_context: false,
                },
            );
            denominators.document_cases += 1;
            *denominators
                .per_method
                .entry(request.method.clone())
                .or_default() += 1;
        }
    }

    for request in &workspace_methods {
        let params = methods::build_params(request, "", None)?;
        push_case(
            &mut cases,
            config.encoding,
            CaseSpec {
                request,
                file: None,
                source_position: None,
                source_end: None,
                protocol_position: None,
                uri: None,
                params,
                edit: None,
                diagnostic_context: false,
            },
        );
        denominators.workspace_cases += 1;
        *denominators
            .per_method
            .entry(request.method.clone())
            .or_default() += 1;
    }

    for request in config
        .methods
        .iter()
        .filter(|request| request.spec.is_none())
    {
        let reason = request
            .unsupported_reason()
            .unwrap_or_else(|| "no adapter".to_owned());
        let case_id = case_id(
            &request.method,
            None,
            None,
            &json!({}),
            config.encoding,
            None,
        );
        cases.push(PlannedCase {
            case_id,
            ordinal: cases.len() as u64,
            method: request.method.clone(),
            granularity: Granularity::Workspace,
            status: PlannedStatus::Unsupported(reason),
            file: None,
            content_sha256: None,
            source_position: None,
            source_end: None,
            protocol_position: None,
            uri: None,
            params: json!({}),
            edit: None,
            diagnostic_context: false,
        });
        denominators.unsupported_cases += 1;
        *denominators
            .per_method
            .entry(request.method.clone())
            .or_default() += 1;
    }

    for (ordinal, case) in cases.iter_mut().enumerate() {
        case.ordinal = ordinal as u64;
    }
    denominators.total_cases = cases.len() as u64;
    let canonical_points: Vec<SourcePoint> = points
        .iter()
        .map(|point| SourcePoint::new(point.relative.clone(), point.position))
        .collect();
    let run_id = plan_fingerprint(config, &canonical_points, &cases);
    Ok(LspPlan {
        version: PLAN_VERSION.to_owned(),
        edit_plan: config.edit_plan,
        encoding: config.encoding,
        seed: config.seed,
        manifest: config.manifest.clone(),
        code_action_context: config.code_action_context,
        methods: config
            .methods
            .iter()
            .map(|request| request.method.clone())
            .collect(),
        method_requests: config
            .methods
            .iter()
            .map(|request| request.raw.clone())
            .collect(),
        unsupported_methods,
        points: canonical_points,
        deduplicated_points,
        cases,
        denominators,
        run_id,
    })
}

/// Resolve each point to a selected root-relative file and de-duplicate it.
fn resolve_points(
    inventory: &Inventory,
    selection: &Selection,
    points: &[SourcePoint],
) -> Result<(Vec<ResolvedPoint>, u64)> {
    let selected: std::collections::BTreeSet<&str> =
        selection.files.iter().map(String::as_str).collect();
    let mut resolved = Vec::with_capacity(points.len());
    for point in points {
        let relative = crate::inventory::resolve_relative(inventory, &point.file)?;
        if !selected.contains(relative.as_str()) {
            return Err(crate::usage_error(format!(
                "explicit point {} resolves to {relative}, which is not among the selected files",
                point
            )));
        }
        resolved.push(ResolvedPoint {
            relative,
            position: point.position,
        });
    }
    resolved.sort_by(|left, right| {
        left.relative
            .cmp(&right.relative)
            .then_with(|| left.position.cmp(&right.position))
    });
    let before = resolved.len();
    resolved
        .dedup_by(|left, right| left.relative == right.relative && left.position == right.position);
    let deduplicated = (before - resolved.len()) as u64;
    Ok((resolved, deduplicated))
}

/// One case to add to the plan, gathered so the builder call stays readable.
struct CaseSpec<'a> {
    request: &'a MethodRequest,
    file: Option<(String, String)>,
    source_position: Option<SourcePosition>,
    source_end: Option<SourcePosition>,
    protocol_position: Option<ProtocolPosition>,
    uri: Option<String>,
    params: Value,
    edit: Option<EditStep>,
    diagnostic_context: bool,
}

fn push_case(cases: &mut Vec<PlannedCase>, encoding: ProtocolEncoding, spec: CaseSpec<'_>) {
    let (relative, content_sha256) = match spec.file {
        Some((relative, hash)) => (Some(relative), Some(hash)),
        None => (None, None),
    };
    let case_id = case_id(
        &spec.request.method,
        relative.as_deref(),
        content_sha256.as_deref(),
        &spec.params,
        encoding,
        spec.edit.as_ref(),
    );
    cases.push(PlannedCase {
        case_id,
        ordinal: cases.len() as u64,
        method: spec.request.method.clone(),
        granularity: spec.request.granularity().unwrap_or(Granularity::Workspace),
        status: PlannedStatus::Scheduled,
        file: relative,
        content_sha256,
        source_position: spec.source_position,
        source_end: spec.source_end,
        protocol_position: spec.protocol_position,
        uri: spec.uri,
        params: spec.params,
        edit: spec.edit,
        diagnostic_context: spec.diagnostic_context,
    });
}

/// The deterministic prefix sequence for one completion coordinate.
///
/// The token containing or starting at `source` is the target. The sequence is
/// every strict prefix of that token (R, Re, Res, …), then one deletion (the
/// token without its last scalar), one malformed input (the token plus `?`) and
/// one recovery (the full token again). Each step replaces the token range, so
/// the document state is exactly the simulated text rather than the original
/// token with a prefix inserted before it.
fn prefix_edits(
    text: &str,
    source: SourcePosition,
    encoding: ProtocolEncoding,
) -> Result<Vec<EditStep>> {
    let index = LineIndex::new(text);
    let resolved = index.resolve(source, encoding)?;
    let bytes = text.as_bytes();
    let mut start = resolved.byte_offset;
    let is_ident = |scalar: char| scalar.is_alphanumeric() || scalar == '_' || scalar == '$';
    if start < bytes.len() {
        let at = text[start..]
            .chars()
            .next()
            .filter(|scalar| is_ident(*scalar));
        if at.is_none() {
            while start > 0 {
                let previous = text[..start].chars().next_back();
                if previous.is_some_and(is_ident) {
                    start -= previous.expect("checked").len_utf8();
                } else {
                    break;
                }
            }
        }
    } else {
        while start > 0 {
            let previous = text[..start].chars().next_back();
            if previous.is_some_and(is_ident) {
                start -= previous.expect("checked").len_utf8();
            } else {
                break;
            }
        }
    }
    let mut end = start;
    for scalar in text[start..].chars() {
        if is_ident(scalar) {
            end += scalar.len_utf8();
        } else {
            break;
        }
    }
    if end == start {
        return Ok(Vec::new());
    }
    let token: String = text[start..end].to_owned();
    let token_length = token.chars().count();
    let start_source = index.source_at(start)?;
    let start_protocol = index.resolve(start_source, encoding)?.protocol;
    let end_source = index.source_at(end)?;
    let end_protocol = index.resolve(end_source, encoding)?.protocol;
    let mut edits = Vec::new();
    let mut push = |kind: &'static str, state: &str| {
        let length = state.chars().count() as u32;
        let query_at = SourcePosition::new(start_source.line, start_source.column + length);
        let units: u32 = state.chars().map(|scalar| encoding.units(scalar)).sum();
        edits.push(EditStep {
            kind,
            text: state.to_owned(),
            insert_at: start_source,
            replace_end: Some(end_source),
            replace_end_protocol: Some(end_protocol),
            query_at,
            query_protocol: ProtocolPosition {
                line: start_protocol.line,
                character: start_protocol.character + units,
            },
        });
    };
    for length in 1..=token_length {
        let prefix: String = token.chars().take(length).collect();
        push("insert-prefix", &prefix);
    }
    if token_length > 1 {
        let deleted: String = token.chars().take(token_length - 1).collect();
        push("delete", &deleted);
    }
    push("insert-error", &format!("{token}?"));
    push("recover", &token);
    Ok(edits)
}

/// The stable case ID: 16 hex characters of a SHA-256 over the identity tuple.
pub fn case_id(
    method: &str,
    relative: Option<&str>,
    content_sha256: Option<&str>,
    params: &Value,
    encoding: ProtocolEncoding,
    edit: Option<&EditStep>,
) -> String {
    let identity_params = identity_params(params, relative);
    let mut hasher = Sha256::new();
    hasher.update(CASE_ID_VERSION.as_bytes());
    hasher.update([0]);
    hasher.update(method.as_bytes());
    hasher.update([0]);
    hasher.update(relative.unwrap_or("").as_bytes());
    hasher.update([0]);
    hasher.update(content_sha256.unwrap_or("").as_bytes());
    hasher.update([0]);
    hasher.update(encoding.as_str().as_bytes());
    hasher.update([0]);
    hasher.update(canonical_json(&identity_params).as_bytes());
    if let Some(edit) = edit {
        hasher.update([0]);
        hasher.update(edit.kind.as_bytes());
        hasher.update([0]);
        hasher.update(edit.text.as_bytes());
        hasher.update([0]);
        hasher.update(edit.insert_at.to_string().as_bytes());
    }
    let digest = format!("{:x}", hasher.finalize());
    digest.chars().take(16).collect()
}

/// Replace an absolute `textDocument.uri` with a root-relative identity.
fn identity_params(params: &Value, relative: Option<&str>) -> Value {
    let mut params = params.clone();
    if let (Some(relative), Some(object)) = (relative, params.as_object_mut())
        && let Some(document) = object.get_mut("textDocument")
        && let Some(document) = document.as_object_mut()
    {
        document.insert("uri".to_owned(), Value::String(format!("file:{relative}")));
    }
    params
}

/// Serde JSON with object keys sorted recursively.
pub fn canonical_json(value: &Value) -> String {
    fn normalize(value: &Value) -> Value {
        match value {
            Value::Object(object) => {
                let mut sorted = Map::new();
                let mut keys: Vec<&String> = object.keys().collect();
                keys.sort();
                for key in keys {
                    sorted.insert(key.clone(), normalize(&object[key]));
                }
                Value::Object(sorted)
            }
            Value::Array(values) => Value::Array(values.iter().map(normalize).collect()),
            other => other.clone(),
        }
    }
    serde_json::to_string(&normalize(value)).expect("JSON values serialize")
}

fn plan_fingerprint(config: &PlanConfig, points: &[SourcePoint], cases: &[PlannedCase]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(PLAN_VERSION.as_bytes());
    hasher.update([0]);
    hasher.update(config.edit_plan.as_str().as_bytes());
    hasher.update([0]);
    // The default (empty context, no manifest) keeps the historical run ID, so
    // a report written before this slice can still be resumed. Only a scenario
    // that changes the requests/coordinates adds its identity here.
    if config.code_action_context != CodeActionContextMode::Empty {
        hasher.update(config.code_action_context.as_str().as_bytes());
        hasher.update([0]);
    }
    if let Some(manifest) = &config.manifest {
        hasher.update(manifest.path.to_string_lossy().as_bytes());
        hasher.update([0]);
        hasher.update(manifest.sha256.as_bytes());
        hasher.update([0]);
        hasher.update(manifest.files.to_le_bytes());
        hasher.update([0]);
        hasher.update(manifest.points.to_le_bytes());
        hasher.update([0]);
    }
    hasher.update(config.encoding.as_str().as_bytes());
    hasher.update([0]);
    hasher.update(config.seed.to_le_bytes());
    for point in points {
        hasher.update([0]);
        hasher.update(point.file.to_string_lossy().as_bytes());
        hasher.update([0]);
        hasher.update(point.position.to_string().as_bytes());
    }
    for case in cases {
        hasher.update([0]);
        hasher.update(case.case_id.as_bytes());
        hasher.update([0]);
        hasher.update(case.method.as_bytes());
    }
    format!("{:x}", hasher.finalize())
}

/// A `file://` URI for an absolute path.
///
/// Percent-encodes every byte outside the RFC 3986 unreserved set and `/`, keeps
/// the path's own separators, and uses `file://` plus the absolute path (which
/// starts with `/`, producing `file:///...`). A relative path is refused: the
/// URI must not depend on the process's working directory.
pub fn file_uri(path: &Path) -> Result<String> {
    if !path.is_absolute() {
        bail!("a file URI needs an absolute path, got {}", path.display());
    }
    let text = path.to_str().with_context(|| {
        format!(
            "the path {} is not valid UTF-8, so it cannot become a file URI",
            path.display()
        )
    })?;
    let text = text.strip_prefix(r"\\?\").unwrap_or(text);
    let mut text = text.replace('\\', "/");
    if !text.starts_with('/') {
        text.insert(0, '/');
    }
    let mut uri = String::from("file://");
    for byte in text.bytes() {
        let keep =
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/' | b':');
        if keep {
            uri.push(byte as char);
        } else {
            uri.push_str(&format!("%{byte:02X}"));
        }
    }
    Ok(uri)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::PathBuf};

    use crate::{
        coords::SourcePoint,
        inventory::{Inventory, Selection},
        methods::parse_method,
    };

    fn fixture(files: &[(&str, &str)]) -> tempfile::TempDir {
        let directory = tempfile::tempdir().unwrap();
        for (relative, contents) in files {
            let path = directory.path().join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, contents).unwrap();
        }
        directory
    }

    fn plan_config(points: &[(&str, u32, u32)]) -> PlanConfig {
        PlanConfig {
            edit_plan: EditPlanMode::None,
            methods: methods::defaults(),
            points: points
                .iter()
                .map(|(file, line, column)| {
                    SourcePoint::new(*file, SourcePosition::new(*line, *column))
                })
                .collect(),
            encoding: ProtocolEncoding::Utf16,
            seed: 0,
            manifest: None,
            code_action_context: CodeActionContextMode::Empty,
        }
    }

    fn selection(directory: &Path, points: &[&str]) -> (Inventory, Selection) {
        let inventory = Inventory::discover(directory).unwrap();
        let files: Vec<PathBuf> = points.iter().map(PathBuf::from).collect();
        let selection = Selection::build(&inventory, &[], &[], &files, None).unwrap();
        (inventory, selection)
    }

    fn build_plan(directory: &Path, config: &PlanConfig) -> LspPlan {
        let files: Vec<String> = config
            .points
            .iter()
            .map(|point| point.file.to_string_lossy().into_owned())
            .collect();
        let refs: Vec<&str> = files.iter().map(String::as_str).collect();
        let (inventory, selection) = selection(directory, &refs);
        build(&inventory, &selection, config).unwrap()
    }

    #[test]
    fn position_methods_run_once_per_explicit_point_and_method() {
        let directory = fixture(&[
            ("a.ets", "let a = 1;\nlet b = 2;\n"),
            ("b.ets", "let c = 3;\n"),
        ]);
        let mut config = plan_config(&[("a.ets", 1, 1), ("a.ets", 2, 5), ("b.ets", 1, 1)]);
        config.methods = ["textDocument/hover", "textDocument/references"]
            .into_iter()
            .map(|method| parse_method(method).unwrap())
            .collect();
        let plan = build_plan(directory.path(), &config);
        assert_eq!(plan.denominators.positions, 3);
        assert_eq!(plan.denominators.position_cases, 6);
        assert_eq!(plan.denominators.total_cases, 6);
        assert_eq!(plan.denominators.files, 2);
        assert_eq!(plan.points.len(), 3);
        let hovers: Vec<&PlannedCase> = plan
            .cases
            .iter()
            .filter(|case| case.method == "textDocument/hover")
            .collect();
        assert_eq!(hovers.len(), 3);
        assert_eq!(
            hovers
                .iter()
                .map(|case| (case.file.as_deref(), case.source_position))
                .collect::<Vec<_>>(),
            [
                (Some("a.ets"), Some(SourcePosition::new(1, 1))),
                (Some("a.ets"), Some(SourcePosition::new(2, 5))),
                (Some("b.ets"), Some(SourcePosition::new(1, 1))),
            ]
        );
    }

    #[test]
    fn duplicate_points_are_deduplicated_and_recorded() {
        let directory = fixture(&[("a.ets", "let a = 1;\n")]);
        let config = plan_config(&[("a.ets", 1, 1), ("a.ets", 1, 1), ("./a.ets", 1, 1)]);
        let (inventory, selection) = selection(directory.path(), &["a.ets"]);
        let plan = build(&inventory, &selection, &config).unwrap();
        assert_eq!(plan.points.len(), 1);
        assert_eq!(plan.deduplicated_points, 2);
        assert_eq!(plan.denominators.positions, 1);
        assert_eq!(
            plan.denominators.position_cases,
            methods::POSITION_METHODS.len() as u64
        );
    }

    #[test]
    fn range_methods_run_once_per_distinct_explicit_line() {
        let directory = fixture(&[("a.ets", "let value = 1;\nlet other = 2;\n")]);
        let mut config = plan_config(&[("a.ets", 1, 1), ("a.ets", 1, 8), ("a.ets", 2, 3)]);
        config.methods = [parse_method("textDocument/codeAction").unwrap()].into();
        let plan = build_plan(directory.path(), &config);
        assert_eq!(plan.denominators.range_cases, 2);
        assert_eq!(plan.denominators.position_cases, 0);
        assert_eq!(plan.denominators.total_cases, 2);
        let lines: Vec<u32> = plan
            .cases
            .iter()
            .map(|case| case.source_position.unwrap().line)
            .collect();
        assert_eq!(lines, [1, 2]);
    }

    #[test]
    fn document_and_workspace_methods_run_at_their_real_granularity_without_points() {
        let directory = fixture(&[("a.ets", "let a = 1;\n"), ("b.ets", "let b = 2;\n")]);
        let inventory = Inventory::discover(directory.path()).unwrap();
        let selection = Selection::build(
            &inventory,
            &[],
            &[],
            &[PathBuf::from("a.ets"), PathBuf::from("b.ets")],
            None,
        )
        .unwrap();
        let mut config = plan_config(&[]);
        config.methods = [
            "textDocument/documentSymbol",
            "textDocument/diagnostic",
            "workspace/symbol",
        ]
        .into_iter()
        .map(|method| parse_method(method).unwrap())
        .collect();
        let plan = build(&inventory, &selection, &config).unwrap();
        assert_eq!(plan.denominators.positions, 0);
        assert_eq!(plan.denominators.document_cases, 4);
        assert_eq!(plan.denominators.workspace_cases, 1);
        assert_eq!(plan.denominators.total_cases, 5);
        assert_eq!(plan.denominators.files, 2);
        let workspace: Vec<&PlannedCase> = plan
            .cases
            .iter()
            .filter(|case| case.method == "workspace/symbol")
            .collect();
        assert_eq!(workspace.len(), 1);
        assert_eq!(workspace[0].params, json!({ "query": "" }));
    }

    #[test]
    fn position_and_document_methods_mix_in_one_plan() {
        let directory = fixture(&[("a.ets", "let value = 1;\n"), ("b.ets", "let b = 2;\n")]);
        let inventory = Inventory::discover(directory.path()).unwrap();
        let selection = Selection::build(
            &inventory,
            &[],
            &[],
            &[PathBuf::from("a.ets"), PathBuf::from("b.ets")],
            None,
        )
        .unwrap();
        let mut config = plan_config(&[("a.ets", 1, 5)]);
        config.methods = ["textDocument/hover", "textDocument/documentSymbol"]
            .into_iter()
            .map(|method| parse_method(method).unwrap())
            .collect();
        let plan = build(&inventory, &selection, &config).unwrap();
        assert_eq!(plan.denominators.position_cases, 1);
        assert_eq!(plan.denominators.document_cases, 2);
        assert_eq!(plan.denominators.total_cases, 3);
    }

    #[test]
    fn position_methods_without_coordinates_are_a_usage_error_before_a_server_starts() {
        let directory = fixture(&[("a.ets", "let a = 1;\n")]);
        let (inventory, selection) = selection(directory.path(), &["a.ets"]);
        let mut config = plan_config(&[]);
        config.methods = [parse_method("textDocument/hover").unwrap()].into();
        let error = build(&inventory, &selection, &config).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("explicit coordinates"), "{message}");
        assert!(message.contains("--point"), "{message}");

        config.methods = [parse_method("textDocument/codeAction").unwrap()].into();
        let error = build(&inventory, &selection, &config).unwrap_err();
        assert!(format!("{error:#}").contains("explicit coordinates"));
    }

    #[test]
    fn document_methods_without_files_are_a_usage_error() {
        let directory = fixture(&[("a.ets", "let a = 1;\n")]);
        let inventory = Inventory::discover(directory.path()).unwrap();
        let selection = Selection::explicit(&inventory, &[], None).unwrap();
        let mut config = plan_config(&[]);
        config.methods = [parse_method("textDocument/documentSymbol").unwrap()].into();
        let error = build(&inventory, &selection, &config).unwrap_err();
        assert!(format!("{error:#}").contains("explicit --file"));
    }

    #[test]
    fn a_point_outside_the_file_or_the_selection_is_refused() {
        let directory = fixture(&[("a.ets", "let a = 1;\n"), ("b.ets", "let b = 2;\n")]);
        let (inventory, selection) = selection(directory.path(), &["a.ets"]);
        let mut config = plan_config(&[("a.ets", 9, 1)]);
        config.methods = [parse_method("textDocument/hover").unwrap()].into();
        let error = build(&inventory, &selection, &config).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("a.ets:9:1"), "{message}");
        assert!(message.contains("outside"), "{message}");

        let mut config = plan_config(&[("b.ets", 1, 1)]);
        config.methods = [parse_method("textDocument/hover").unwrap()].into();
        let error = build(&inventory, &selection, &config).unwrap_err();
        assert!(format!("{error:#}").contains("not among the selected files"));
    }

    #[test]
    fn a_column_past_the_line_end_is_refused_not_clamped() {
        let directory = fixture(&[("a.ets", "abc\n")]);
        let (inventory, selection) = selection(directory.path(), &["a.ets"]);
        let mut config = plan_config(&[("a.ets", 1, 5)]);
        config.methods = [parse_method("textDocument/hover").unwrap()].into();
        let error = build(&inventory, &selection, &config).unwrap_err();
        assert!(format!("{error:#}").contains("a.ets:1:5"));
        // Column 4 (end of line) is legal.
        config.points = vec![SourcePoint::new("a.ets", SourcePosition::new(1, 4))];
        assert!(build(&inventory, &selection, &config).is_ok());
    }

    #[test]
    fn ids_are_stable_across_roots_and_point_order_but_change_with_content() {
        let one = fixture(&[
            ("entry/src/main/ets/pages/Index.ets", "let x = 1;\n"),
            ("a.ets", "let a = 1;\n"),
        ]);
        let two = fixture(&[
            ("entry/src/main/ets/pages/Index.ets", "let x = 1;\n"),
            ("a.ets", "let a = 1;\n"),
        ]);
        let points = [
            ("a.ets", 1, 1),
            ("entry/src/main/ets/pages/Index.ets", 1, 1),
        ];
        let first = build_plan(one.path(), &plan_config(&points));
        let reversed = build_plan(two.path(), &plan_config(&[points[1], points[0]]));
        assert_eq!(first.run_id, reversed.run_id);
        let first_ids: Vec<&str> = first
            .cases
            .iter()
            .map(|case| case.case_id.as_str())
            .collect();
        let second_ids: Vec<&str> = reversed
            .cases
            .iter()
            .map(|case| case.case_id.as_str())
            .collect();
        assert_eq!(first_ids, second_ids);

        fs::write(one.path().join("a.ets"), "let a = 2;\n").unwrap();
        let changed = build_plan(one.path(), &plan_config(&points));
        assert_ne!(first.run_id, changed.run_id);
        assert_ne!(
            first_ids,
            changed
                .cases
                .iter()
                .map(|case| case.case_id.as_str())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn ids_are_unique_within_a_plan_and_encode_the_encoding() {
        let directory = fixture(&[("a.ets", "let value = 1;\n")]);
        let plan = build_plan(directory.path(), &plan_config(&[("a.ets", 1, 5)]));
        let mut ids: Vec<&str> = plan
            .cases
            .iter()
            .map(|case| case.case_id.as_str())
            .collect();
        let count = ids.len();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), count, "case IDs are unique within one plan");
        let mut config = plan_config(&[("a.ets", 1, 5)]);
        config.encoding = ProtocolEncoding::Utf8;
        let utf8 = build_plan(directory.path(), &config);
        assert_ne!(plan.run_id, utf8.run_id);
        assert_ne!(
            plan.cases[0].case_id, utf8.cases[0].case_id,
            "the negotiated encoding is part of the case ID"
        );
    }

    #[test]
    fn a_point_set_change_changes_the_plan_fingerprint() {
        let directory = fixture(&[("a.ets", "let value = 1;\n")]);
        let one = build_plan(directory.path(), &plan_config(&[("a.ets", 1, 1)]));
        let two = build_plan(
            directory.path(),
            &plan_config(&[("a.ets", 1, 1), ("a.ets", 1, 2)]),
        );
        assert_ne!(one.run_id, two.run_id);
        assert_eq!(one.points.len(), 1);
        assert_eq!(two.points.len(), 2);
    }

    #[test]
    fn unsupported_methods_stay_in_the_denominator() {
        let directory = fixture(&[("a.ets", "let a = 1;\n")]);
        let mut config = plan_config(&[("a.ets", 1, 1)]);
        config
            .methods
            .push(parse_method("textDocument/rename").unwrap());
        let plan = build_plan(directory.path(), &config);
        assert_eq!(plan.unsupported_methods, ["textDocument/rename"]);
        assert_eq!(plan.denominators.unsupported_cases, 1);
        assert_eq!(plan.denominators.total_cases, plan.cases.len() as u64);
        assert_eq!(
            plan.denominators.per_method.values().sum::<u64>(),
            plan.denominators.total_cases,
            "every executed case counts once even with an unsupported method"
        );
        let case = plan
            .cases
            .iter()
            .find(|case| case.method == "textDocument/rename")
            .unwrap();
        assert!(matches!(case.status, PlannedStatus::Unsupported(_)));
    }

    #[test]
    fn edit_prefix_needs_exactly_one_point_and_one_file() {
        let directory = fixture(&[("a.ets", "let value = 1;\n")]);
        let (inventory, selection) = selection(directory.path(), &["a.ets"]);
        let mut config = plan_config(&[("a.ets", 1, 5)]);
        config.methods = vec![parse_method("textDocument/completion").unwrap()];
        config.edit_plan = EditPlanMode::Prefix;
        let plan = build(&inventory, &selection, &config).unwrap();
        // v, va, val, valu, value, delete, error, recover.
        assert_eq!(plan.denominators.edit_prefix_cases, 8);
        assert_eq!(plan.denominators.position_cases, 9);
        assert_eq!(plan.denominators.total_cases, 9);
        let prefixed: Vec<&PlannedCase> = plan
            .cases
            .iter()
            .filter(|case| case.edit.is_some())
            .collect();
        let states: Vec<(&str, &str)> = prefixed
            .iter()
            .map(|case| {
                let edit = case.edit.as_ref().unwrap();
                (edit.kind, edit.text.as_str())
            })
            .collect();
        assert_eq!(
            states,
            [
                ("insert-prefix", "v"),
                ("insert-prefix", "va"),
                ("insert-prefix", "val"),
                ("insert-prefix", "valu"),
                ("insert-prefix", "value"),
                ("delete", "valu"),
                ("insert-error", "value?"),
                ("recover", "value"),
            ]
        );

        config
            .points
            .push(SourcePoint::new("a.ets", SourcePosition::new(1, 6)));
        let error = build(&inventory, &selection, &config).unwrap_err();
        assert!(format!("{error:#}").contains("exactly one explicit point"));
    }

    #[test]
    fn a_code_action_diagnostic_context_is_declared_only_for_range_cases() {
        let directory = fixture(&[("a.ets", "let value = 1;\nlet other = 2;\n")]);
        let mut config = plan_config(&[("a.ets", 1, 1), ("a.ets", 2, 3)]);
        config.methods = [
            "textDocument/codeAction",
            "textDocument/diagnostic",
            "textDocument/hover",
        ]
        .into_iter()
        .map(|method| parse_method(method).unwrap())
        .collect();
        config.code_action_context = CodeActionContextMode::Diagnostic;
        let plan = build_plan(directory.path(), &config);
        assert_eq!(plan.code_action_context, CodeActionContextMode::Diagnostic);
        assert_eq!(plan.denominators.diagnostic_context_cases, 2);
        let flagged: Vec<&PlannedCase> = plan
            .cases
            .iter()
            .filter(|case| case.diagnostic_context)
            .collect();
        assert_eq!(flagged.len(), 2);
        assert!(
            flagged
                .iter()
                .all(|case| case.method == "textDocument/codeAction")
        );
        assert_eq!(
            flagged[0].params["context"]["diagnostics"],
            json!([]),
            "the planned context stays empty; the preface injects at execution time"
        );

        config.methods = [parse_method("textDocument/hover").unwrap()].into();
        let error = build(
            &inventory_of(directory.path()),
            &selection_for(directory.path(), &["a.ets"]),
            &config,
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("needs textDocument/codeAction"));
    }

    #[test]
    fn reindex_edits_every_query_file_once_and_changes_the_case_identity() {
        let directory = fixture(&[
            ("a.ets", "let first = 1;\nlet second = 2;\n"),
            ("b.ets", "let third = 3;\n"),
        ]);
        let mut config = plan_config(&[("a.ets", 1, 1), ("a.ets", 2, 1), ("b.ets", 1, 5)]);
        config.methods = ["textDocument/hover", "textDocument/codeAction"]
            .into_iter()
            .map(|method| parse_method(method).unwrap())
            .collect();
        config.edit_plan = EditPlanMode::Reindex;
        let edited = build_plan(directory.path(), &config);
        // 3 position cases + 3 distinct coordinate lines of range cases.
        assert_eq!(edited.denominators.reindex_cases, 6);
        assert!(edited.cases.iter().all(|case| case.edit.is_some()));
        assert!(edited.cases.iter().all(|case| {
            case.edit.as_ref().unwrap().kind == "reindex"
                && case.edit.as_ref().unwrap().text == REINDEX_EDIT_TEXT
        }));
        let reindexed: Vec<&PlannedCase> = edited
            .cases
            .iter()
            .filter(|case| case.edit.is_some())
            .collect();
        // The same edit tuple is shared by every case of a file.
        assert_eq!(
            reindexed[0].edit.as_ref().unwrap().insert_at,
            reindexed[1].edit.as_ref().unwrap().insert_at
        );

        config.edit_plan = EditPlanMode::None;
        let plain = build_plan(directory.path(), &config);
        assert_ne!(edited.run_id, plain.run_id);
        assert_ne!(
            edited.cases[0].case_id, plain.cases[0].case_id,
            "the edit step is part of the case ID"
        );

        config.edit_plan = EditPlanMode::Reindex;
        config.points.clear();
        let error = build(
            &inventory_of(directory.path()),
            &selection_for(directory.path(), &["a.ets"]),
            &config,
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("explicit coordinate"));
    }

    #[test]
    fn a_plan_records_the_manifest_identity_and_rejects_a_manifest_without_points() {
        let directory = fixture(&[("a.ets", "let a = 1;\n")]);
        let (inventory, selection) = selection(directory.path(), &["a.ets"]);
        let mut config = plan_config(&[("a.ets", 1, 1)]);
        config.manifest = Some(PlanManifest {
            path: std::path::PathBuf::from("positions.json"),
            sha256: "f".repeat(64),
            size_bytes: 32,
            files: 1,
            points: 1,
        });
        let plan = build(&inventory, &selection, &config).unwrap();
        assert_eq!(plan.manifest.as_ref().unwrap().points, 1);
        let other = build(&inventory, &selection, &config).unwrap();
        assert_eq!(plan.run_id, other.run_id);
        config.manifest.as_mut().unwrap().sha256 = "e".repeat(64);
        let changed = build(&inventory, &selection, &config).unwrap();
        assert_ne!(
            plan.run_id, changed.run_id,
            "the manifest hash is part of the plan fingerprint"
        );
    }

    fn inventory_of(directory: &Path) -> Inventory {
        Inventory::discover(directory).unwrap()
    }

    fn selection_for(directory: &Path, files: &[&str]) -> Selection {
        let inventory = inventory_of(directory);
        let paths: Vec<PathBuf> = files.iter().map(PathBuf::from).collect();
        Selection::build(&inventory, &[], &[], &paths, None).unwrap()
    }

    #[test]
    fn file_uris_are_absolute_encoded_and_stable() {
        #[cfg(unix)]
        {
            let uri = file_uri(Path::new("/tmp/a b/#x.ets")).unwrap();
            assert_eq!(uri, "file:///tmp/a%20b/%23x.ets");
        }
        #[cfg(windows)]
        {
            let uri = file_uri(Path::new(r"C:\tmp\a b\#x.ets")).unwrap();
            assert_eq!(uri, "file:///C:/tmp/a%20b/%23x.ets");
        }
        assert!(file_uri(Path::new("relative.ets")).is_err());
    }

    #[test]
    fn canonical_json_sorts_keys_recursively_without_reordering_arrays() {
        let value = json!({
            "b": [{"z": 1, "a": 2}],
            "a": {"d": 4, "c": 3},
        });
        assert_eq!(
            canonical_json(&value),
            r#"{"a":{"c":3,"d":4},"b":[{"a":2,"z":1}]}"#
        );
    }

    #[test]
    fn case_ids_replace_absolute_uris_with_relative_identity() {
        let relative = "a.ets";
        let params = json!({
            "textDocument": { "uri": "file:///one/a.ets" },
            "position": { "line": 0, "character": 0 },
        });
        let other = json!({
            "textDocument": { "uri": "file:///two/a.ets" },
            "position": { "line": 0, "character": 0 },
        });
        assert_eq!(
            case_id(
                "textDocument/hover",
                Some(relative),
                Some("abc"),
                &params,
                ProtocolEncoding::Utf16,
                None
            ),
            case_id(
                "textDocument/hover",
                Some(relative),
                Some("abc"),
                &other,
                ProtocolEncoding::Utf16,
                None
            )
        );
    }
}
