//! The configuration-language LSP projection and the document router.
//!
//! This module is the **protocol edge** for HarmonyOS `*.json`/`*.json5`
//! documents and owns three things:
//!
//! 1. **Routing** ([`document_kind`]): which pipeline a request URI belongs to.
//!    A `.json`/`.json5` path is [`DocumentKind::Json`]/[`DocumentKind::Json5`]
//!    and is answered by the configuration pipeline; an unknown extension —
//!    including `.jsonc`, which belongs to the editor's built-in JSONC support
//!    — is [`DocumentKind::Other`] and is answered with nothing.
//!    Neither ever falls back to the ArkTS pipeline (plan §2.2, §5).
//! 2. **Query setup** ([`query`]): the document text (editor overlay first, then
//!    the published input), its dialect, and its [`ConfigRole`] from the
//!    load-time [`ConfigLayout`].
//!    [`ConfigLayout`]: crate::config_lang::ConfigLayout
//! 3. **Projection**: `config_lang`'s protocol-agnostic answers become
//!    `lsp_types` values, with every byte range converted through the document's
//!    [`LineIndex`](crate::text::LineIndex) — the only conversion site is
//!    [`to_lsp_range`].
//!
//! No query reads a file, starts a process or touches the network: the schema
//! registry and layout are captured in the snapshot by the state owner, and a
//! path whose text no load published answers `None` (fail closed) instead of
//! reading through the provider (`R1-NO-QUERY-IO`).
//!
//! # Result ids
//!
//! A pull-diagnostics `resultId` must change whenever an answer could change, so
//! [`diagnostics`] folds the document's text and version, its dialect and role,
//! and the role's schema identity into the digest. The resource index revision is
//! folded in by the resource half once that surface lands; the policy token is
//! part of the id so a server upgrade cannot answer `unchanged` to a client
//! holding an older report.

use crate::analysis::snapshot::AnalysisSnapshot;

/// The module-level `build-profile.json5` fact context.
const MODULE_BUILD_PROFILE_CONTEXT: &str = "module-build-profile";
use crate::config_lang::paths::{CURRENT_MODULE_PROFILE_CONTEXT, MODULE_PROFILE_PUBLISHED};
use crate::config_lang::permission_catalog;
use crate::config_lang::schema::overlay::{
    CompositeIdentity, ConfigFacts, FA_MODULE_CONFIG_CONTEXT, FactValue, OverlayIdentity,
    PATH_FAMILY, RELATION_RULES, RelationLimits, SDK_RULES, SemanticFamily, overlay_identity,
    relation_rules_digest,
};
use crate::config_lang::schema::overlay_facts::{
    FORM_CONFIG_CONTEXT, MODULE_CONTEXT, OverlayFinding, OverlayOutcome, QuerySdkFacts,
    build_profile_provenance, completion_values, context_path, definition_target, findings,
    merge_document, project_config_facts,
};
use crate::config_lang::{
    CompletionCompleteness, CompletionKind, CompletionOutcome, ConfigCompletion, ConfigDiagnostic,
    ConfigDialect, ConfigDocument, ConfigLimits, ConfigPathRef, ConfigRole, DiagnosticSeverity,
    HoverOutcome, NamePosition, NameScan, SchemaRegistry, name_completion, name_definitions,
    name_diagnostics, name_hover, path_completion, path_definition_target, path_definitions,
    path_diagnostics, path_hover, path_references, path_rule_findings,
};
use crate::features::caret::Lexer;
use crate::features::lsp_projection::{
    LinkTarget, to_document_links, to_lsp_range, to_lsp_range_in,
};
use crate::resources::{
    RCall, RCompletionOutcome, ResourceLimits, ResourceRefParse, config_diagnostics,
    config_reference_completion, config_references, r_hover,
};
use crate::text::{Document, DocumentKind, LineIndex, TextPosition, path_to_uri, uri_to_path};
use std::path::Path;

/// The diagnostics policy revision, folded into every configuration result id.
///
/// Bump this when the set of diagnostics the configuration pipeline publishes,
/// or the stages it runs, changes — never when a schema's wording does (that
/// moves the id through the schema identity). It is what makes a client that
/// kept a result id across a server upgrade receive a full report instead of
/// `unchanged`. `config-syntax-schema-v2` added the Stage-manifest roles and the
/// `propertyNames` membership check; `config-syntax-schema-paths-v2` adds the
/// configuration path-reference surfaces (completion, hover, definition and the
/// `path` diagnostics) on top of it, and
/// `config-syntax-schema-paths-names-v1` adds the project-level name surfaces —
/// the same three answers for product, signing-configuration, module-target,
/// build-option and build-mode references, plus the `project-name` diagnostics;
/// `-v2` adds the shared `main-pages-missing` and `resource-duplicate` rules so
/// a new server cannot treat their results as unchanged from the prior policy.
const CONFIG_DIAGNOSTIC_POLICY: &str = "config-syntax-schema-paths-names-overlay-v1";

/// The pipeline a request URI belongs to.
///
/// This is the one routing decision every config-aware dispatch site asks.
/// It is derived from the URI's **path** only: the client's `languageId` is
/// not consulted, because an unknown extension must stay
/// [`DocumentKind::Other`] rather than being pulled into the ArkTS pipeline by
/// a compatibility fallback.
pub fn document_kind(uri: &str) -> DocumentKind {
    match uri_to_path(uri) {
        Some(path) => DocumentKind::from_path(&path),
        // A non-`file:` URI names no path this server can serve, and a truncated
        // or non-UTF-8 escape names no path either: both answer nothing.
        None => DocumentKind::Other,
    }
}

/// The module a document path belongs to, for resource **visibility**.
///
/// P0 visibility is "current module → AppScope" (plan §9), so a resource read
/// must know which module the referencing document lives in. The answer is a
/// function of the document's own path (never of the SDK root or a resource
/// root): the deepest project module whose directory contains it, or `None` for
/// a document no module owns (an `AppScope` document, a scratch file) — which
/// the resource layer reads as "AppScope only".
///
/// The match is against the module **root** rather than
/// `ProjectModel::module_for_file`'s source root: the latter only covers
/// `src/main/ets`, while a `$type:name` reference lives in
/// `build-profile.json5`, `module.json5`, `oh-package.json5` and the resource
/// files, none of which sit under a source root.
pub(crate) fn document_module(snapshot: &AnalysisSnapshot, uri: &str) -> Option<String> {
    let path = uri_to_path(uri)?;
    referencing_module(&snapshot.project, &path)
}

fn referencing_module(
    project: &crate::project::model::ProjectModel,
    path: &Path,
) -> Option<String> {
    project
        .modules
        .iter()
        .filter(|module| path.starts_with(&module.root))
        .max_by_key(|module| module.root.components().count())
        .map(|module| module.name.clone())
}

/// One configuration document ready to be queried: its text, its dialect, and
/// the role the project layout assigns it.
pub struct ConfigQuery {
    /// The document the ranges are measured in. It is the editor overlay when
    /// the client has the file open, else the text a load published for it.
    pub document: Document,
    pub dialect: ConfigDialect,
    pub role: ConfigRole,
}

/// Resolve `uri` to a configuration query, or `None` when it is not a
/// configuration document this snapshot can answer for.
///
/// The miss cases are all "answer nothing", never a read:
///
/// * a non-`file:` URI, or a `file:` URI that decodes to no path;
/// * a path whose kind is not [`DocumentKind::Json`]/[`DocumentKind::Json5`];
/// * a `.json`/`.json5` path whose text neither an open overlay nor a
///   published input holds (the provider is never consulted).
fn query(snapshot: &AnalysisSnapshot, uri: &str) -> Option<ConfigQuery> {
    let path = uri_to_path(uri)?;
    let dialect = DocumentKind::from_path(&path).config_dialect()?;
    let document = match snapshot.document(uri) {
        // The overlay is authoritative while the client has the file open,
        // which is what makes an unsaved buffer's text win over the disk.
        Some(document) => (**document).clone(),
        // Closed on disk: the published input answers, read-free. A path no
        // load published answers `None` rather than reading through the seam.
        None => snapshot.input_document(uri)?,
    };
    let role = snapshot.config().layout.role_of(&path);
    Some(ConfigQuery {
        document,
        dialect,
        role,
    })
}

/// Parse `query`'s text into the tolerant configuration document the schema
/// evaluator reads.
///
/// The tree budget is derived from the registry's own [`ConfigLimits`]
/// (`parse_with_config_limits`), so the syntax and schema layers cannot
/// disagree about what "degraded" means.
fn parsed(query: &ConfigQuery) -> ConfigDocument {
    ConfigDocument::parse_with_config_limits(
        query.document.text(),
        query.dialect,
        &ConfigLimits::default(),
    )
}

/// The overlay facts this query reads.
///
/// The project-level documents come from the snapshot's published/overlay
/// texts; the queried module manifest is added under the one `module` context,
/// so an unsaved manifest edit is what the rule sees. A document the load did
/// not publish contributes no context at all.
fn overlay_facts(snapshot: &AnalysisSnapshot, query: &ConfigQuery) -> ConfigFacts {
    let mut facts = project_config_facts(snapshot);
    if query.role == ConfigRole::ModuleManifest {
        merge_document(&mut facts, MODULE_CONTEXT, query.document.text());
    }
    // `ValidateUtil.isDefaultCheck` runs on a form configuration's `forms[]`,
    // so the queried document is published under its own context; reading it as
    // a module manifest would make the rule answer about the wrong collection.
    if query.role == ConfigRole::FormConfig {
        merge_document(&mut facts, FORM_CONFIG_CONTEXT, query.document.text());
    }
    // The FA legacy module configuration is its own document model
    // (`module.deviceType`, not the Stage `module.deviceTypes`), so it is
    // published under a context of its own rather than read as a manifest.
    if query.role == ConfigRole::FaModuleConfig {
        merge_document(&mut facts, FA_MODULE_CONFIG_CONTEXT, query.document.text());
    }
    // The collection and path rules read module-build-profile facts: `apiType`
    // selects the FA-only device rule and `strictMode.harLocalDependencyCheck`
    // enables the local-dependency check. Merging the module's own build profile
    // here keeps an unsaved module document and its profile in one observation.
    if matches!(
        query.role,
        ConfigRole::ModuleManifest | ConfigRole::ModulePackage | ConfigRole::FaModuleConfig
    ) && let Some(path) = uri_to_path(query.document.uri())
        && let Some(root) = snapshot.config().layout.module_root_of(&path)
        && let Some(text) = snapshot.text_for_path(&root.join("build-profile.json5"))
    {
        merge_document(&mut facts, MODULE_BUILD_PROFILE_CONTEXT, &text);
        // The local-dependency rule must distinguish this module's published
        // profile (a missing flag disables the check) from the project-wide
        // synthesized `apiType` context (not evidence about this module).
        facts.insert(
            CURRENT_MODULE_PROFILE_CONTEXT,
            MODULE_PROFILE_PUBLISHED,
            FactValue::Text("true".to_string()),
        );
    }
    facts
}

/// The citation of the queried build-profile text, when the document is that
/// role: an unsaved edit must be cited by its own digest, not the load's.
fn current_build_profile_provenance(
    snapshot: &AnalysisSnapshot,
    query: &ConfigQuery,
) -> Option<crate::config_lang::schema::overlay::SdkFactProvenance> {
    (query.role == ConfigRole::ProjectBuildProfile)
        .then(|| build_profile_provenance(query.document.text(), &snapshot.project.config_digest))
}

/// The overlay findings for `query`'s document.
fn overlay_findings(
    snapshot: &AnalysisSnapshot,
    query: &ConfigQuery,
    parsed: &ConfigDocument,
    facts: &ConfigFacts,
) -> Vec<OverlayFinding> {
    let sdk = QuerySdkFacts {
        frozen: snapshot.config().sdk_facts.as_ref(),
        config: facts,
        current: current_build_profile_provenance(snapshot, query),
    };
    let mut findings = findings(query.role, parsed, facts, &sdk, &RelationLimits::default());
    let Some(path) = uri_to_path(query.document.uri()) else {
        return findings;
    };
    let references = path_refs(snapshot, query, parsed);
    let path_findings = path_rule_findings(
        query.role,
        parsed,
        &path,
        &snapshot.config().layout,
        snapshot.config().paths.as_ref(),
        facts,
        &references,
    );
    findings.extend(path_findings.into_iter().map(|finding| OverlayFinding {
        rule_id: finding.rule_id,
        family: SemanticFamily::Path,
        role: query.role,
        field: finding.field,
        path: finding.path,
        origin: finding.origin,
        outcome: OverlayOutcome::Path(finding.outcome),
        provenances: Vec::new(),
        range: finding.range,
        counterpart: None,
    }));
    findings.sort_by(|left, right| {
        left.range
            .start()
            .cmp(&right.range.start())
            .then_with(|| left.range.end().cmp(&right.range.end()))
            .then_with(|| left.rule_id.cmp(right.rule_id))
    });
    findings
}

/// The text of a finding's value and the offset of that text inside the
/// document (after any opening quote). Completion uses both to tell the kind
/// segment from the reference name.
fn finding_value<'a>(
    document: &'a Document,
    parsed: &ConfigDocument,
    finding: &OverlayFinding,
) -> Option<(&'a str, crate::text::TextPosition)> {
    let node = parsed.cst().value_at_path(&finding.path)?;
    let range = parsed.cst().node_range(node);
    let start = usize::from(range.start());
    let end = usize::from(range.end());
    let text = document.text().get(start..end)?;
    let (value, offset) = match text.chars().next() {
        Some(quote @ ('"' | '\'')) if text.ends_with(quote) && text.len() >= 2 => (
            text.get(1..text.len() - 1)?,
            range.start() + crate::text::TextPosition::from(1),
        ),
        _ => (text, range.start()),
    };
    Some((value, offset))
}

/// Whether the finding's own field exists in the document.
///
/// A finding for an *absent* field is anchored on the nearest enclosing value;
/// that range must not capture a hover or completion anywhere in the parent
/// object, so only a present field is offered to those two surfaces.
fn finding_has_value(parsed: &ConfigDocument, finding: &OverlayFinding) -> bool {
    parsed.cst().value_at_path(&finding.path).is_some()
}

/// The violated overlay rules as configuration diagnostics.
///
/// `Unknown` and `NotApplicable` are never reported: a fact the load did not
/// publish is not a violation. A vendor rule is an error; a hapx convention is
/// a warning, because hapx does not claim the vendor enforces it.
fn overlay_diagnostics(
    snapshot: &AnalysisSnapshot,
    query: &ConfigQuery,
    parsed: &ConfigDocument,
    facts: &ConfigFacts,
) -> Vec<ConfigDiagnostic> {
    overlay_findings(snapshot, query, parsed, facts)
        .into_iter()
        .filter(|finding| finding.outcome.is_violation())
        .filter_map(|finding| {
            let message = finding.diagnostic_message()?;
            let severity = if finding.origin.is_vendor() {
                DiagnosticSeverity::Error
            } else {
                DiagnosticSeverity::Warning
            };
            Some(ConfigDiagnostic::new(
                finding.range,
                severity,
                finding.diagnostic_code(),
                message,
                "overlay",
            ))
        })
        .collect()
}

/// The path-valued fields of `query`'s document.
///
/// Every path-consuming surface calls this: one tolerant parse, one compiled
/// path family (`config_lang::paths::PATH_FAMILY`, declared in
/// `config_lang::schema::overlay`) and one frozen target universe
/// (`snapshot.config().paths`), so completion, hover, definition and
/// diagnostics cannot disagree about which value is a path or where it points.
fn path_refs(
    snapshot: &AnalysisSnapshot,
    query: &ConfigQuery,
    parsed: &ConfigDocument,
) -> Vec<ConfigPathRef> {
    match uri_to_path(query.document.uri()) {
        Some(path) => path_references(parsed, query.role, &path, &snapshot.config().layout),
        None => Vec::new(),
    }
}

/// The live name scan for `query`'s document, or `None` when its path resolves
/// to nothing.
///
/// One scan per request feeds all three answers, so the declaration/reference
/// split, the scope a value resolves in and the overlay positions are the same
/// facts hover, definition and completion see (`config_lang::names`).
fn name_scan(
    snapshot: &AnalysisSnapshot,
    query: &ConfigQuery,
    parsed: &ConfigDocument,
) -> Option<NameScan> {
    let path = crate::base_db::path_key(&uri_to_path(query.document.uri())?);
    Some(NameScan::scan(
        parsed,
        query.role,
        &path,
        &snapshot.config().names,
    ))
}

/// The caret's byte offset in `document`.
///
/// The position → offset direction is `features::caret`'s, per
/// `tests/architecture/layer_guard.rs`: this asks the request-scoped [`Lexer`] for a caret
/// and reads its clamped offset. The lexed token stream is not used by the
/// configuration pipeline (the tolerant JSON CST is), so no JSON text is ever
/// *parsed* as ArkTS; the lexer is only the sanctioned position→offset entry.
fn offset_at(document: &Document, position: lsp_types::Position) -> TextPosition {
    let lexer = Lexer::new();
    lexer.caret(document, position).offset()
}

// --------------------------------------------------------------- completion

/// Config document completion.
///
/// `None` when `uri` is not a configuration document; otherwise the projected
/// [`CompletionList`](lsp_types::CompletionList) whose `is_incomplete` flag is
/// the evaluator's real completeness verdict
/// ([`CompletionOutcome::is_incomplete`]) — never a constant.
pub fn config_completion(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    position: lsp_types::Position,
) -> Option<lsp_types::CompletionList> {
    let query = query(snapshot, uri)?;
    let parsed = parsed(&query);
    let offset = offset_at(&query.document, position);
    // A permission-name value is answered by the bundled HAPX permission
    // catalog before any schema stage: the catalog is the domain vocabulary,
    // while the schema can only describe a free string. A caret outside that
    // one field falls through unchanged.
    if let Some(outcome) = permission_catalog::completion(
        parsed.cst(),
        query.role,
        offset,
        snapshot.config().permissions.as_ref(),
    ) {
        return Some(project_completion(&query.document, outcome));
    }
    // A field an overlay rule governs is answered from that rule's facts: the
    // allowed matrix values or the resource-kind prefixes, before any generic
    // resource-kind list can offer a value the rule does not accept.
    if let Some(completion) = overlay_completion(snapshot, &query, &parsed, offset) {
        return Some(completion);
    }
    // A caret inside a path-valued field is answered by the path model: the
    // schema can only describe the string, while the project's own files and
    // directories are the useful candidates. Anywhere else the schema stage
    // answers as before.
    let references = path_refs(snapshot, &query, &parsed);
    if let Some(outcome) = path_completion(&snapshot.config().paths, &references, offset) {
        return Some(project_completion(&query.document, outcome));
    }
    // A caret inside a project-level name **reference** (`applyToProducts`,
    // `products[].signingConfig`, a `modules[].targets[].name`, a
    // `buildModeBinder` mapping, `buildModeName`) is answered by the name model:
    // the names this project declares are the useful candidates and the schema
    // can only describe a free string. A **declaration** is the act of naming
    // something new, so it is never offered the candidates of the vocabulary it
    // declares, and there the schema stage keeps its own answer.
    if let Some(scan) = name_scan(snapshot, &query, &parsed) {
        let names = snapshot.config().names.as_ref();
        let answered = scan
            .at(offset)
            .is_some_and(|reference| reference.position() == NamePosition::Reference);
        if answered && let Some(outcome) = name_completion(&scan, names, offset) {
            return Some(project_completion(&query.document, outcome));
        }
    }
    // A caret inside a `$type:name` reference's type or name segment is answered
    // by the resource model, over the **one** merged visibility the hover,
    // definition and diagnostics surfaces read. The schema can only describe the
    // string, and this answer is available with no schema at all — a project
    // whose DevEco installation cannot be read still completes its references.
    let visibility = snapshot.resource_visibility(document_module(snapshot, uri).as_deref());
    if let Some(outcome) = config_reference_completion(
        &visibility,
        &parsed,
        query.role,
        offset,
        &ResourceLimits::default(),
    ) {
        return Some(project_completion(
            &query.document,
            resource_completion_outcome(outcome),
        ));
    }
    let analysis = snapshot
        .config()
        .registry
        .analyze(&parsed, query.role, offset);
    Some(project_completion(&query.document, analysis.completions))
}

/// The values an overlay rule permits at `offset`, when the caret is inside a
/// governed field's value.
///
/// Only a fact the producer published can offer candidates. A `MatrixRow`
/// offers the row's values; a resource-type rule offers the `$kind:` prefixes
/// it accepts. A minimum matrix offers nothing: its answer is an ordering, not
/// a set.
fn overlay_completion(
    snapshot: &AnalysisSnapshot,
    query: &ConfigQuery,
    parsed: &ConfigDocument,
    offset: TextPosition,
) -> Option<lsp_types::CompletionList> {
    let facts = overlay_facts(snapshot, query);
    let sdk = QuerySdkFacts {
        frozen: snapshot.config().sdk_facts.as_ref(),
        config: &facts,
        current: current_build_profile_provenance(snapshot, query),
    };
    let mut items = Vec::new();
    let mut claimed = false;
    for finding in overlay_findings(snapshot, query, parsed, &facts) {
        if !finding_has_value(parsed, &finding) {
            continue;
        }
        let Some((value, value_start)) = finding_value(&query.document, parsed, &finding) else {
            continue;
        };
        let Some(candidates) = completion_values(&finding, offset, value, value_start, &sdk) else {
            continue;
        };
        claimed = true;
        for (value, detail) in candidates.values {
            items.push(ConfigCompletion {
                label: value.clone(),
                kind: CompletionKind::EnumMember,
                detail: Some(detail),
                documentation: None,
                insert_text: value.clone(),
                insert_text_is_snippet: false,
                replace: candidates.replace,
                sort_text: format!("2{value}"),
            });
        }
    }
    if !claimed {
        return None;
    }
    Some(project_completion(
        &query.document,
        CompletionOutcome {
            items,
            completeness: CompletionCompleteness::Complete,
            degraded: Vec::new(),
        },
    ))
}

/// The resource layer's completion answer as the configuration pipeline's own
/// outcome, so **one** projection ([`project_completion`]) builds every
/// configuration completion item: the resource half cannot drift from the
/// schema half's `textEdit`, `sortText` or insert-text-format semantics.
///
/// The resource answer grades incompleteness as a boolean; an incomplete one is
/// `Truncated` — a real answer the budgets or the merged visibility shortened —
/// never `Unavailable`, which would claim there is nothing to answer with. The
/// candidate kind is `Value` for kinds and names alike, exactly as the sibling
/// `$r` channel projects them (`features::resource`).
///
/// The resource layer's own degradation reasons are not carried across: they are
/// plain strings where this pipeline's `degraded` field is its own typed enum,
/// the protocol projects only the completeness verdict, and the sibling `$r`
/// channel drops them the same way.
fn resource_completion_outcome(outcome: RCompletionOutcome) -> CompletionOutcome {
    CompletionOutcome {
        items: outcome
            .items
            .iter()
            .map(|item| ConfigCompletion {
                label: item.label.clone(),
                kind: CompletionKind::Value,
                detail: item.detail.clone(),
                documentation: None,
                insert_text: item.insert_text.clone(),
                insert_text_is_snippet: false,
                replace: outcome.replace,
                sort_text: item.label.clone(),
            })
            .collect(),
        completeness: if outcome.is_incomplete {
            CompletionCompleteness::Truncated
        } else {
            CompletionCompleteness::Complete
        },
        degraded: Vec::new(),
    }
}

/// Project a [`CompletionOutcome`] into the protocol's `CompletionList`.
fn project_completion(
    document: &Document,
    outcome: CompletionOutcome,
) -> lsp_types::CompletionList {
    let is_incomplete = outcome.is_incomplete();
    let items = outcome
        .items
        .iter()
        .map(|item| project_completion_item(document, item))
        .collect();
    lsp_types::CompletionList {
        is_incomplete,
        items,
    }
}

/// One configuration completion candidate as a protocol item.
///
/// `textEdit` is used rather than `insertText` because the replacement range is
/// exact (it never eats a comma, quote or comment; `config_lang` computes it):
/// the client replaces exactly that span. A snippet insert text is marked as
/// such so a snippet-capable client expands it; today's evaluator produces
/// plain text.
fn project_completion_item(
    document: &Document,
    item: &ConfigCompletion,
) -> lsp_types::CompletionItem {
    let documentation = item.documentation.as_ref().map(|value| {
        lsp_types::Documentation::MarkupContent(lsp_types::MarkupContent {
            kind: lsp_types::MarkupKind::Markdown,
            value: value.clone(),
        })
    });
    lsp_types::CompletionItem {
        label: item.label.clone(),
        kind: Some(completion_kind(item.kind)),
        detail: item.detail.clone(),
        documentation,
        sort_text: Some(item.sort_text.clone()),
        text_edit: Some(lsp_types::CompletionTextEdit::Edit(lsp_types::TextEdit {
            range: to_lsp_range(document, item.replace),
            new_text: item.insert_text.clone(),
        })),
        insert_text_format: Some(if item.insert_text_is_snippet {
            lsp_types::InsertTextFormat::SNIPPET
        } else {
            lsp_types::InsertTextFormat::PLAIN_TEXT
        }),
        ..lsp_types::CompletionItem::default()
    }
}

fn completion_kind(kind: crate::config_lang::CompletionKind) -> lsp_types::CompletionItemKind {
    use crate::config_lang::CompletionKind;
    match kind {
        CompletionKind::Property => lsp_types::CompletionItemKind::PROPERTY,
        CompletionKind::Value => lsp_types::CompletionItemKind::VALUE,
        CompletionKind::EnumMember => lsp_types::CompletionItemKind::ENUM_MEMBER,
        CompletionKind::Snippet => lsp_types::CompletionItemKind::SNIPPET,
        CompletionKind::Required => lsp_types::CompletionItemKind::PROPERTY,
    }
}

// --------------------------------------------------------------------- hover

/// Config document hover: schema title/description/type for the key or value,
/// plus the resource summary once the resource half lands.
pub fn config_hover(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    position: lsp_types::Position,
) -> Option<lsp_types::Hover> {
    let query = query(snapshot, uri)?;
    let parsed = parsed(&query);
    let offset = offset_at(&query.document, position);
    let facts = overlay_facts(snapshot, &query);
    let mut findings: Vec<OverlayFinding> = overlay_findings(snapshot, &query, &parsed, &facts)
        .into_iter()
        .filter(|finding| {
            finding_has_value(&parsed, finding)
                && offset >= finding.range.start()
                && offset <= finding.range.end()
        })
        .collect();
    // More than one rule can observe the same caret (a whole-array rule and a
    // per-element rule, or a UA minimum and a matrix minimum). Every finding
    // contributes its block, most specific first so the member's own answer
    // leads.
    findings.sort_by_key(|finding| finding.range.len());
    let finding = findings.first();
    let merged = |mut hover: lsp_types::Hover| {
        for finding in &findings {
            hover = merge_overlay_hover(hover, Some(finding));
        }
        hover
    };
    // A known permission name's documentation is the catalog entry: its
    // cataloged level, grant mode, version and notes. An unknown name keeps
    // the schema's own answer, because the catalog never invents an entry.
    if let Some(hover) = permission_catalog::hover(
        parsed.cst(),
        query.role,
        offset,
        snapshot.config().permissions.as_ref(),
    ) {
        return Some(merged(project_hover(&query.document, &hover)));
    }
    // A `$type:name` reference is not a schema value: the resource identity is
    // the useful hover, and it is the **same** rendering the ETS `$r` side
    // answers (the resource module's own `r_hover`, driven with a projection of
    // the config reference as a call). It never claims which qualifier a device
    // would pick.
    if let Some(hover) = resource_reference_hover(snapshot, &query, &parsed, offset) {
        return Some(merged(hover));
    }
    // A path-valued field's useful hover is its target, not the schema's
    // description of a string.
    let references = path_refs(snapshot, &query, &parsed);
    if let Some(hover) = path_hover(&snapshot.config().paths, &references, offset) {
        return Some(merged(project_hover(&query.document, &hover)));
    }
    // A project name's useful hover is its **identity**: whether the caret is on a
    // declaration or a reference, which scope owns it, and which declarations a
    // reference resolves to. The schema's description of a free string cannot say
    // any of that, so the name model answers for both positions.
    if let Some(scan) = name_scan(snapshot, &query, &parsed)
        && let Some(hover) = name_hover(&scan, snapshot.config().names.as_ref(), offset)
    {
        return Some(merged(project_hover(&query.document, &hover)));
    }
    let analysis = snapshot
        .config()
        .registry
        .analyze(&parsed, query.role, offset);
    match analysis.hover {
        Some(hover) => Some(merged(project_hover(&query.document, &hover))),
        // No schema answer, but the overlay still has one: every finding at the
        // caret contributes, and an `Unknown` is exactly what must be visible.
        None => finding.map(|first| {
            let mut hover = overlay_finding_hover(&query.document, first);
            for finding in &findings[1..] {
                hover = merge_overlay_hover(hover, Some(finding));
            }
            hover
        }),
    }
}

/// Append an overlay verdict to an existing hover, so a schema/resource/path
/// answer keeps its own content and the rule identity is still observable.
fn merge_overlay_hover(
    mut hover: lsp_types::Hover,
    finding: Option<&OverlayFinding>,
) -> lsp_types::Hover {
    let Some(finding) = finding else {
        return hover;
    };
    let overlay = finding.hover_text();
    match &mut hover.contents {
        lsp_types::HoverContents::Markup(markup) => {
            markup.value.push_str("\n\n---\n\n");
            markup.value.push_str(&overlay);
        }
        // Every producer in this pipeline renders Markdown; a client-provided
        // scalar/array shape is not one of our hovers, so the overlay text is
        // the safer replacement than a mixed array of marked strings.
        _ => {
            hover.contents = lsp_types::HoverContents::Markup(lsp_types::MarkupContent {
                kind: lsp_types::MarkupKind::Markdown,
                value: overlay,
            });
        }
    }
    hover
}

fn overlay_finding_hover(document: &Document, finding: &OverlayFinding) -> lsp_types::Hover {
    lsp_types::Hover {
        contents: lsp_types::HoverContents::Markup(lsp_types::MarkupContent {
            kind: lsp_types::MarkupKind::Markdown,
            value: finding.hover_text(),
        }),
        range: Some(to_lsp_range(document, finding.range)),
    }
}

/// The resource hover for the `$type:name` reference at `offset`, when there is
/// one.
///
/// The config reference is projected onto the resource module's own
/// [`RCall`] shape (a static, unshadowed reference whose argument range is the
/// reference's exact source range) so **one** renderer — the one the ETS side
/// uses — produces the markdown and the truncation/completeness degradation,
/// over the **one** merged visibility the ETS side answers from
/// ([`resource_visibility`](crate::analysis::snapshot::AnalysisSnapshot::resource_visibility)).
/// This is projection, not a second implementation.
fn resource_reference_hover(
    snapshot: &AnalysisSnapshot,
    query: &ConfigQuery,
    parsed: &ConfigDocument,
    offset: TextPosition,
) -> Option<lsp_types::Hover> {
    let visibility =
        snapshot.resource_visibility(document_module(snapshot, query.document.uri()).as_deref());
    for reference in config_references(parsed) {
        if offset < reference.range.start() || offset > reference.range.end() {
            continue;
        }
        let call = RCall {
            call_range: reference.range,
            argument_range: reference.range,
            quote: '"',
            raw: reference.value.clone(),
            string_literal: true,
            parsed: ResourceRefParse::Static(reference.id.clone()),
            shadowed: false,
            is_rawfile: false,
        };
        let hover = r_hover(
            &visibility,
            std::slice::from_ref(&call),
            reference.range.start(),
        )?;
        return Some(lsp_types::Hover {
            contents: lsp_types::HoverContents::Markup(lsp_types::MarkupContent {
                kind: lsp_types::MarkupKind::Markdown,
                value: hover.markdown,
            }),
            range: Some(to_lsp_range_in(
                query.document.text(),
                query.document.line_index(),
                hover.range,
            )),
        });
    }
    None
}

fn project_hover(document: &Document, hover: &HoverOutcome) -> lsp_types::Hover {
    lsp_types::Hover {
        contents: lsp_types::HoverContents::Markup(lsp_types::MarkupContent {
            kind: lsp_types::MarkupKind::Markdown,
            value: hover.markdown.clone(),
        }),
        range: Some(to_lsp_range(document, hover.range)),
    }
}

// ---------------------------------------------------------------- definition

/// Config document definition: **a recognized field key** resolves to the exact
/// range that declares it in the current trusted toolchain Schema,
/// a `$string:name` / `$media:name` / `$profile:name` **value** resolves to every
/// declaration the referencing document's merged
/// [`ResourceVisibility`](crate::resources::ResourceVisibility) carries for that
/// identity — its own module, its declared dependencies, `AppScope` — `base`
/// first, and a path-valued field resolves to the file or directory the frozen
/// inputs prove it names.
///
/// The two halves answer different questions and never overlap: the Schema half
/// is a *field's* definition (where the contract names this key), the other two
/// are a *value's* project or resource definition. Which key counts as
/// recognized, how a local `$ref`, a combinator branch or a `then`/`else`
/// aggregate, and where an archive-backed Schema's bytes are presented are all
/// [`SchemaRegistry::field_definitions`]'s rules, decided in
/// `config_lang::schema::definition`; this function only turns a range that
/// module measured against the Schema's own text into protocol coordinates.
/// Nothing here re-parses a Schema, reads a file, or invents a target for a
/// free-form string: a key the Schema does not declare answers nothing, exactly
/// as a reference the index cannot resolve answers nothing rather than a guessed
/// location. A binary media declaration projects its empty range to
/// `(0,0)-(0,0)` and still names the file the editor can open.
pub fn config_definitions(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    position: lsp_types::Position,
) -> Vec<lsp_types::Location> {
    let Some(query) = query(snapshot, uri) else {
        return Vec::new();
    };
    let parsed = parsed(&query);
    let offset = offset_at(&query.document, position);
    let visibility = snapshot.resource_visibility(document_module(snapshot, uri).as_deref());
    let mut locations: Vec<lsp_types::Location> = Vec::new();
    // The field's own definition first: the Schema declaration of the key the
    // caret is on, in the Schema this session loaded. The ranges are the
    // owning module's, measured against the Schema's source text, so the only
    // conversion here is the one every surface already goes through.
    let registry = snapshot.config().registry.clone();
    if let Some(source) = registry.schema_source(query.role) {
        for definition in registry
            .field_definitions(&parsed, query.role, offset)
            .definitions
        {
            let Ok(uri) = path_to_uri(&definition.file).parse() else {
                continue;
            };
            let location = lsp_types::Location {
                uri,
                range: to_lsp_range_in(source.text(), source.line_index(), definition.range),
            };
            if !locations.contains(&location) {
                locations.push(location);
            }
        }
    }
    for reference in config_references(&parsed) {
        if offset < reference.range.start() || offset > reference.range.end() {
            continue;
        }
        for declaration in visibility.variants(&reference.id) {
            let Ok(uri) = path_to_uri(&declaration.file).parse() else {
                continue;
            };
            let text = snapshot
                .text_for_path(&declaration.file)
                .unwrap_or_default();
            let line_index = LineIndex::new(&text);
            let location = lsp_types::Location {
                uri,
                range: to_lsp_range_in(&text, &line_index, declaration.name_range),
            };
            if !locations.contains(&location) {
                locations.push(location);
            }
        }
    }
    // A project name reference is defined by every declaration that answers to it
    // **in its scope**; a declaration is defined by itself, never by a same-named
    // object in another module or product scope.
    if let Some(scan) = name_scan(snapshot, &query, &parsed) {
        for target in name_definitions(&scan, snapshot.config().names.as_ref(), offset) {
            let Ok(uri) = path_to_uri(target.file()).parse() else {
                continue;
            };
            // The declaration's own document decides the coordinates: its overlay
            // text when the client holds it open, else the text a load published.
            let text = snapshot.text_for_path(target.file()).unwrap_or_default();
            let line_index = LineIndex::new(&text);
            let location = lsp_types::Location {
                uri,
                range: to_lsp_range_in(&text, &line_index, target.range()),
            };
            if !locations.contains(&location) {
                locations.push(location);
            }
        }
    }
    // A path field's definition is the proven target: the file itself, or a
    // directory's `oh-package.json5` when the inputs hold one.
    let references = path_refs(snapshot, &query, &parsed);
    for target in path_definitions(&snapshot.config().paths, &references, offset) {
        let Ok(uri) = path_to_uri(&target).parse() else {
            continue;
        };
        // The target is named by its path, not by a declaration inside it, so
        // its own start is the honest position (`(0,0)-(0,0)` for a file whose
        // text this snapshot never published).
        let location = lsp_types::Location {
            uri,
            range: lsp_types::Range::default(),
        };
        if !locations.contains(&location) {
            locations.push(location);
        }
    }
    // An overlay rule's counterpart is the definition of its governed field:
    // the `oh-package.modelVersion` an equality rule compares, for example.
    if let Some(location) = overlay_definition(snapshot, &query, &parsed, offset)
        && !locations.contains(&location)
    {
        locations.push(location);
    }
    locations
}

/// The document links a configuration document carries.
///
/// Two lexical facts of the same parsed document are projected, both from the
/// frozen index the other configuration surfaces already read:
///
/// * every path-valued field's **proven** target ([`path_definition_target`]),
///   the same target `textDocument/definition` names for that value;
/// * every `$type:name` resource reference's first visible declaration, and
///   only in a role that carries resource references — a
///   `build-profile.json5` string that happens to spell `$string:x` is not a
///   resource reference.
///
/// A field the inputs cannot prove, a resource the visibility does not declare
/// and a role that carries no references contribute nothing: the query never
/// guesses a target from an incomplete index. Ranges and targets are projected
/// through this document's own line index by [`to_document_links`].
pub(crate) fn config_links(snapshot: &AnalysisSnapshot, uri: &str) -> Vec<lsp_types::DocumentLink> {
    let Some(query) = query(snapshot, uri) else {
        return Vec::new();
    };
    let parsed = parsed(&query);
    let mut targets = Vec::new();
    for reference in path_refs(snapshot, &query, &parsed) {
        if let Some(target) = path_definition_target(&snapshot.config().paths, &reference) {
            targets.push(LinkTarget {
                range: reference.content,
                target,
            });
        }
    }
    if crate::resources::config_refs::carries_references(query.role) {
        let visibility = snapshot.resource_visibility(document_module(snapshot, uri).as_deref());
        for reference in config_references(&parsed) {
            if let Some(declaration) = visibility.variants(&reference.id).into_iter().next() {
                targets.push(LinkTarget {
                    range: reference.range,
                    target: declaration.file.clone(),
                });
            }
        }
    }
    to_document_links(&query.document, targets)
}

/// The definition an overlay rule points at, when the caret is on its governed
/// field.
fn overlay_definition(
    snapshot: &AnalysisSnapshot,
    query: &ConfigQuery,
    parsed: &ConfigDocument,
    offset: TextPosition,
) -> Option<lsp_types::Location> {
    let facts = overlay_facts(snapshot, query);
    let finding = overlay_findings(snapshot, query, parsed, &facts)
        .into_iter()
        .find(|finding| {
            finding_has_value(parsed, finding)
                && offset >= finding.range.start()
                && offset <= finding.range.end()
        })?;
    let target = definition_target(&finding)?;
    let path = context_path(&snapshot.project.root, target.context)?;
    let text = snapshot.text_for_path(&path)?;
    let dialect = DocumentKind::from_path(&path).config_dialect()?;
    let document = ConfigDocument::parse(&text, dialect);
    let segments: Vec<String> = target
        .path
        .iter()
        .map(|segment| (*segment).to_string())
        .collect();
    let node = document.cst().value_at_path(&segments)?;
    let range = document.cst().node_range(node);
    let line_index = LineIndex::new(&text);
    Some(lsp_types::Location {
        uri: path_to_uri(&path).parse().ok()?,
        range: to_lsp_range_in(&text, &line_index, range),
    })
}

// --------------------------------------------------------------- diagnostics

/// A configuration document's pull-diagnostics report: the stable `resultId`
/// and the diagnostics, already projected.
pub struct ConfigDiagnostics {
    pub result_id: String,
    pub items: Vec<lsp_types::Diagnostic>,
}

/// The protocol-free diagnostics of one configuration document.
///
/// The shared pipeline (tolerant JSON5 parse, schema, resource references,
/// path references and project-name checks) is computed here once; the LSP
/// projection and the project checker both consume this list. `None` when
/// `uri` is not a configuration document this snapshot can answer for. A role
/// with no schema still gets its syntax and reference diagnostics — the schema
/// stage contributes nothing, which is the honest degradation, not silence.
pub fn config_document_diagnostics(
    snapshot: &AnalysisSnapshot,
    uri: &str,
) -> Option<Vec<ConfigDiagnostic>> {
    let query = query(snapshot, uri)?;
    let facts = overlay_facts(snapshot, &query);
    Some(diagnostics_for(snapshot, uri, &query, &facts))
}

fn diagnostics_for(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    query: &ConfigQuery,
    overlay: &ConfigFacts,
) -> Vec<ConfigDiagnostic> {
    let parsed = parsed(query);
    let registry = snapshot.config().registry.as_ref();
    let mut diagnostics: Vec<ConfigDiagnostic> = parsed.syntax_diagnostics().to_vec();
    diagnostics.extend(registry.validate(&parsed, query.role));
    // A configuration file is also a place `$type:name` references appear
    // (`module.json5`, `app.json5`); those resolve against the same resource
    // identity as ETS `$r`, through the **same** merged visibility the ETS side
    // answers from — and a missing target is only reported when that visibility
    // is complete (`config_diagnostics` enforces that).
    let visibility = snapshot.resource_visibility(document_module(snapshot, uri).as_deref());
    diagnostics.extend(config_diagnostics(&visibility, &parsed, query.role));
    if query.role == ConfigRole::ElementResource
        && let Some(path) = uri_to_path(uri)
    {
        diagnostics.extend(crate::resources::config_duplicate_diagnostics(
            &visibility,
            &path,
        ));
    }
    // A path-valued field's proven-missing target (`srcEntry`, `srcPath`,
    // `main`/`types`, a local `file:` dependency) is a real project error, and
    // the same frozen index the other three surfaces read answers it.
    let path_index = snapshot.config().paths.as_ref();
    let references = path_refs(snapshot, query, &parsed);
    diagnostics.extend(path_diagnostics(path_index, &references));
    diagnostics.extend(main_pages_diagnostics(snapshot, query, &parsed));
    // An unknown project name (a reference into a scope this load proved and that
    // declares nothing of the kind) and a duplicate declaration inside one scope
    // are real project errors, answered from the same scan the other three
    // surfaces read. Two same-named declarations in **different** scopes are
    // legal and produce nothing.
    let name_index = snapshot.config().names.as_ref();
    if let Some(scan) = name_scan(snapshot, query, &parsed) {
        diagnostics.extend(name_diagnostics(&scan, name_index));
    }
    diagnostics.extend(overlay_diagnostics(snapshot, query, &parsed, overlay));
    // Stable order: by start, then end, then code, so two runs on one document
    // produce byte-identical reports (the result id digest already implies it,
    // but a deterministic list is what a diffing client sees).
    diagnostics.sort_by(|left, right| {
        left.range
            .start()
            .cmp(&right.range.start())
            .then_with(|| left.range.end().cmp(&right.range.end()))
            .then_with(|| left.code.cmp(right.code))
    });
    diagnostics
}

/// `main_pages.json` page references that name no source file.
///
/// The schema validates the document's shape; this rule resolves each `src`
/// entry against the module's frozen source enumeration. It reports only when
/// the parent directory's published listing is complete and holds no candidate
/// (`<page>.ets` or the spelling as written), so a missing negative observation
/// never invents a finding. The diagnostic is anchored on the whole `src`
/// member because a per-array-element range is not part of the tolerant CST
/// API; the message names the exact page.
fn main_pages_diagnostics(
    snapshot: &AnalysisSnapshot,
    query: &ConfigQuery,
    parsed: &ConfigDocument,
) -> Vec<ConfigDiagnostic> {
    if query.role != ConfigRole::ProfileMainPages {
        return Vec::new();
    }
    let Some(path) = uri_to_path(query.document.uri()) else {
        return Vec::new();
    };
    let Some(module) = snapshot
        .project
        .modules
        .iter()
        .filter(|module| path.starts_with(&module.root))
        .max_by_key(|module| module.root.components().count())
    else {
        return Vec::new();
    };
    let Some(value) = parsed.semantic() else {
        return Vec::new();
    };
    let Some(pages) = value.get("src").and_then(serde_json::Value::as_array) else {
        return Vec::new();
    };
    let Some(src) = parsed.cst().value_at_path(&["src".to_owned()]) else {
        return Vec::new();
    };
    let range = parsed.cst().node_range(src);
    let mut diagnostics = Vec::new();
    for page in pages {
        let Some(page) = page.as_str() else { continue };
        let base = module.root.join("src/main/ets").join(page);
        let mut candidates = vec![base.clone()];
        if base.extension().is_none() {
            candidates.push(base.with_extension("ets"));
        }
        if candidates
            .iter()
            .any(|candidate| snapshot.inputs().file(candidate).is_some())
        {
            continue;
        }
        let Some(parent) = candidates[0].parent() else {
            continue;
        };
        let Some(listing) = snapshot.inputs().dir(parent) else {
            // The parent was not enumerated: absence is unproven, so stay
            // silent rather than inventing a missing page.
            continue;
        };
        if listing.truncated() {
            continue;
        }
        let names = listing
            .files
            .iter()
            .filter_map(|file| file.file_name())
            .collect::<Vec<_>>();
        if candidates.iter().any(|candidate| {
            candidate
                .file_name()
                .is_some_and(|name| names.contains(&name))
        }) {
            continue;
        }
        diagnostics.push(ConfigDiagnostic::new(
            range,
            crate::config_lang::DiagnosticSeverity::Error,
            "main-pages-missing",
            format!(
                "main page `{page}` has no source file under {}",
                module.root.join("src/main/ets").display()
            ),
            "path",
        ));
    }
    diagnostics
}

/// Config document diagnostics for the LSP pull path: the shared list plus
/// the stable `resultId` and the projected `lsp_types` values.
pub fn config_pull_diagnostics(
    snapshot: &AnalysisSnapshot,
    uri: &str,
) -> Option<ConfigDiagnostics> {
    let query = query(snapshot, uri)?;
    let overlay = overlay_facts(snapshot, &query);
    let diagnostics = diagnostics_for(snapshot, uri, &query, &overlay);
    let registry = snapshot.config().registry.as_ref();
    let resources = snapshot.config().resources.as_ref();
    let items = diagnostics
        .iter()
        .map(|diagnostic| to_lsp_config_diagnostic(&query.document, diagnostic))
        .collect();
    let config_facts_digest = overlay.digest();
    let relation_digest = relation_rules_digest(RELATION_RULES);
    let revisions = ResultRevisions {
        resource: resources.revision(),
        path: snapshot.config().paths.revision(),
        name: snapshot.config().names.revision(),
        config_facts: &config_facts_digest,
        sdk_facts: &snapshot.config().sdk_facts_digest,
        relation: &relation_digest,
    };
    let result_id = result_id(&query, registry, &revisions);
    Some(ConfigDiagnostics { result_id, items })
}

/// Pull reports for every **open** configuration document, sorted by URI.
///
/// The workspace pull report enumerates the editor's open buffers; the ArkTS
/// enumeration is filtered to source documents, so this is the configuration
/// half. A closed configuration file is not reported, exactly like a closed
/// source file.
pub(crate) fn open_diagnostics(snapshot: &AnalysisSnapshot) -> Vec<(String, ConfigDiagnostics)> {
    let mut reports: Vec<(String, ConfigDiagnostics)> = snapshot
        .documents()
        .into_iter()
        .filter(|document| document_kind(document.uri()).is_config())
        .filter_map(|document| {
            let uri = document.uri().to_string();
            config_pull_diagnostics(snapshot, &uri).map(|report| (uri, report))
        })
        .collect();
    reports.sort_by(|left, right| left.0.cmp(&right.0));
    reports
}

/// Convert one configuration diagnostic into its protocol value (`source`
/// stays the producing stage: `json5`, `schema`, `resource`, or `path`).
pub(crate) fn to_lsp_config_diagnostic(
    document: &Document,
    diagnostic: &ConfigDiagnostic,
) -> lsp_types::Diagnostic {
    lsp_types::Diagnostic {
        range: to_lsp_range(document, diagnostic.range),
        severity: Some(severity(diagnostic.severity)),
        code: Some(lsp_types::NumberOrString::String(
            diagnostic.code.to_string(),
        )),
        code_description: None,
        source: Some(diagnostic.source.to_string()),
        message: diagnostic.message.clone(),
        related_information: None,
        tags: None,
        data: None,
    }
}

fn severity(severity: DiagnosticSeverity) -> lsp_types::DiagnosticSeverity {
    match severity {
        DiagnosticSeverity::Error => lsp_types::DiagnosticSeverity::ERROR,
        DiagnosticSeverity::Warning => lsp_types::DiagnosticSeverity::WARNING,
        DiagnosticSeverity::Information => lsp_types::DiagnosticSeverity::INFORMATION,
        DiagnosticSeverity::Hint => lsp_types::DiagnosticSeverity::HINT,
    }
}

/// The stable digest behind a configuration `resultId`.
///
/// The inputs are exactly the answers' dependencies: the diagnostics policy,
/// the document's text and version, the document kind's dialect, the resolved
/// role, the role's **vendor** schema identity (or an explicit `no-schema`
/// token), the role's **overlay** identity when hapx declares rules for it, and
/// the three frozen index revisions the path, resource and name answers read.
/// The two identities are independent: a vendor Schema digest never replaces an
/// overlay digest and vice versa, which is why an overlay declaration change
/// moves the id without pretending the vendor bytes changed. Unrelated changes —
/// another file, another document kind — do not move it. No timestamps, so a
/// repeated pull on one snapshot answers `unchanged`.
/// The revision and digest inputs of a configuration `resultId`.
struct ResultRevisions<'a> {
    resource: u64,
    path: u64,
    name: u64,
    config_facts: &'a str,
    sdk_facts: &'a str,
    relation: &'a str,
}

fn result_id(
    query: &ConfigQuery,
    registry: &SchemaRegistry,
    revisions: &ResultRevisions<'_>,
) -> String {
    let overlay = overlay_identity(&PATH_FAMILY, query.role, SDK_RULES);
    let composite = registry
        .identity(query.role)
        .map(|vendor| CompositeIdentity {
            vendor: vendor.clone(),
            overlay: overlay.clone(),
        });
    result_id_with_identity(query, composite.as_ref(), overlay.as_ref(), revisions)
}

/// The digest [`result_id`] builds once the role's identities are resolved.
///
/// The composite identity is the single cache-key input when a vendor Schema
/// exists: it folds the complete vendor identity (role, product, version,
/// dialect, the full digest, source, origin, adapter, license and amendment) and
/// the applicable overlay half. A role with no vendor Schema still folds its
/// overlay token separately, and a stale overlay revision contributes nothing.
///
/// Split from `result_id` so a test can feed two identities through the exact
/// folding code the server runs.
fn result_id_with_identity(
    query: &ConfigQuery,
    composite: Option<&CompositeIdentity>,
    overlay: Option<&OverlayIdentity>,
    revisions: &ResultRevisions<'_>,
) -> String {
    use sha2::Digest as _;

    let mut hasher = sha2::Sha256::new();
    let mut input = |part: &[u8]| {
        hasher.update(part);
        hasher.update([0xff]);
    };
    input(CONFIG_DIAGNOSTIC_POLICY.as_bytes());
    input(query.dialect.name().as_bytes());
    input(query.role.name().as_bytes());
    input(&query.document.version().to_le_bytes());
    input(query.document.text().as_bytes());
    // A configuration file's `$type:name` diagnostics depend on the resource
    // index, so its opaque revision is an input of the id: a resource
    // declaration changing on disk invalidates a cached report even when this
    // document's text did not move.
    input(&revisions.resource.to_le_bytes());
    // The path diagnostics depend on the frozen target universe for the same
    // reason: a file appearing or disappearing moves the report without the
    // document moving.
    input(&revisions.path.to_le_bytes());
    // The name diagnostics depend on the frozen declaration universe for the same
    // reason: a product or target declared, renamed or removed on disk moves the
    // report without this document moving.
    input(&revisions.name.to_le_bytes());
    match composite {
        // One composite revision: the vendor digest is still readable through
        // `vendor_sha256`, and the overlay never replaces it.
        Some(composite) => input(composite.revision_hex().as_bytes()),
        None => {
            input(b"no-schema");
            match overlay {
                Some(overlay) if overlay.is_applicable() => {
                    input(overlay.short_token().as_bytes());
                }
                Some(_) | None => input(b"no-overlay"),
            }
        }
    }
    // The facts an overlay rule reads are inputs of their own: an unsaved
    // `modelVersion` in another document, a changed SDK matrix or an edited
    // relation declaration can move a verdict without moving this text.
    input(revisions.config_facts.as_bytes());
    input(revisions.sdk_facts.as_bytes());
    input(revisions.relation.as_bytes());
    let digest = hasher.finalize();
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config_lang::schema::overlay::{
        PATH_FIELD_DECLARATIONS, PATH_SELECTORS, PathFamily, PathSegment,
    };
    use crate::config_lang::{ADAPTER, SchemaDialect, SchemaIdentity, SchemaProduct, SchemaSource};

    /// A selector change moves the overlay token *and* the configuration
    /// `resultId` that folds it. The test drives the same folding code as
    /// [`result_id`], with two identities that differ only in one selector's
    /// key path.
    #[test]
    fn a_selector_change_moves_the_configuration_result_id() {
        let query = ConfigQuery {
            document: Document::new("file:///project/module.json5", 1, "{}"),
            dialect: ConfigDialect::Json5,
            role: ConfigRole::ModuleManifest,
        };
        let before = overlay_identity(&PATH_FAMILY, query.role, SDK_RULES)
            .expect("the module manifest declares path fields");

        let mut selectors = PATH_SELECTORS.to_vec();
        let entry = selectors
            .iter_mut()
            .find(|selector| selector.field == "module-src-entry")
            .expect("the module srcEntry selector");
        entry.segments = &[
            PathSegment::Key("module"),
            PathSegment::Key("srcEntryRenamed"),
        ];
        let changed = PathFamily {
            fields: PATH_FIELD_DECLARATIONS,
            selectors: Box::leak(selectors.into_boxed_slice()),
        };
        let after = overlay_identity(&changed, query.role, SDK_RULES)
            .expect("the changed selector still binds a declared field");
        assert_ne!(
            before.short_token(),
            after.short_token(),
            "the fixture premise: the selector change moves the overlay token"
        );

        let revisions = ResultRevisions {
            resource: 1,
            path: 2,
            name: 3,
            config_facts: "",
            sdk_facts: "",
            relation: "",
        };
        let id = |overlay: &OverlayIdentity| {
            result_id_with_identity(&query, None, Some(overlay), &revisions)
        };
        assert_ne!(
            id(&before),
            id(&after),
            "a selector change moves the overlay token folded into resultId"
        );
        // Equal inputs still answer one id: the difference above is the
        // selector, not hash noise.
        assert_eq!(id(&before), id(&before.clone()));
    }

    /// The composite identity is the cache key: either half moving moves the
    /// id, while each half stays readable and the vendor digest is untouched. A
    /// stale overlay revision is readable but contributes nothing.
    #[test]
    fn the_composite_identity_is_the_cache_key() {
        let query = ConfigQuery {
            document: Document::new("file:///project/module.json5", 1, "{}"),
            dialect: ConfigDialect::Json5,
            role: ConfigRole::ModuleManifest,
        };
        let revisions = ResultRevisions {
            resource: 1,
            path: 2,
            name: 3,
            config_facts: "",
            sdk_facts: "",
            relation: "",
        };
        let overlay = overlay_identity(&PATH_FAMILY, query.role, SDK_RULES)
            .expect("the module manifest declares path fields");
        let vendor = SchemaIdentity {
            role: ConfigRole::ModuleManifest,
            product: SchemaProduct::HarmonyStage,
            version: "26.0.0.851".to_string(),
            dialect: SchemaDialect::Draft07,
            sha256: [7; 32],
            source: SchemaSource::Toolchain,
            origin: "sdk/default/hms/toolchains/modulecheck/module.json".to_string(),
            adapter: ADAPTER,
            license: "read from your own installation",
            amendment: None,
        };

        let before = CompositeIdentity {
            vendor: vendor.clone(),
            overlay: Some(overlay.clone()),
        };
        let mut changed_overlay = overlay.clone();
        changed_overlay.sha256[0] ^= 0xff;
        let after = CompositeIdentity {
            vendor: vendor.clone(),
            overlay: Some(changed_overlay),
        };
        let id = |composite: &CompositeIdentity| {
            result_id_with_identity(
                &query,
                Some(composite),
                composite.overlay.as_ref(),
                &revisions,
            )
        };
        assert_ne!(id(&before), id(&after), "an overlay change moves the id");
        assert_eq!(
            before.vendor_sha256(),
            after.vendor_sha256(),
            "the vendor digest is not replaced"
        );

        let mut other_vendor = vendor.clone();
        other_vendor.sha256 = [9; 32];
        let other = CompositeIdentity {
            vendor: other_vendor,
            overlay: Some(overlay.clone()),
        };
        assert_ne!(id(&before), id(&other), "a vendor change moves the id");
        assert_eq!(
            before.overlay.as_ref().expect("overlay").sha256_hex(),
            other.overlay.as_ref().expect("overlay").sha256_hex()
        );

        // Every vendor-identity field that can change an answer must move the
        // cache key, while the vendor's own digest stays exactly the same.
        let mut variants: Vec<(&str, CompositeIdentity)> = Vec::new();
        let mut push = |label: &'static str, mutate: &dyn Fn(&mut SchemaIdentity)| {
            let mut changed = vendor.clone();
            mutate(&mut changed);
            variants.push((
                label,
                CompositeIdentity {
                    vendor: changed,
                    overlay: Some(overlay.clone()),
                },
            ));
        };
        push("adapter", &|identity| identity.adapter = "deveco-res/6");
        push("version", &|identity| {
            identity.version = "26.0.0.900".to_string()
        });
        push("source", &|identity| {
            identity.source = SchemaSource::Bundled
        });
        push("origin", &|identity| {
            identity.origin = "sdk/default/hms/toolchains/modulecheck/other.json".to_string()
        });
        for (label, changed) in &variants {
            assert_ne!(
                id(&before),
                id(changed),
                "a {label} change must move the resultId"
            );
            assert_eq!(
                before.vendor_sha256(),
                changed.vendor_sha256(),
                "a {label} change must not change the vendor digest"
            );
        }

        let mut stale = overlay;
        stale.revision = "hapx-overlay/2";
        assert!(!stale.is_applicable());
        assert_eq!(
            result_id_with_identity(&query, None, Some(&stale), &revisions),
            result_id_with_identity(&query, None, None, &revisions),
            "a stale overlay revision contributes nothing to the cache key"
        );
    }
}
