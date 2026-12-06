//! Missing **named export** reports.
//!
//! # The defect
//!
//! A local relative import could name an export the target module never
//! publishes and the shared check pipeline said nothing:
//!
//! ```text
//! // util.ets
//! export const present: number = 1;
//!
//! // Index.ets
//! import { absent } from './util';
//! ```
//!
//! The real Hvigor/ArkTS compile fails with
//! `Module '"./util"' has no exported member 'absent'.`; `hapx check` exited
//! `0` with only the misleading unused-binding warning (TS 6133). The
//! differential oracle measured this as the `import-missing-named-export`
//! false negative. The same silence covered a named **re-export** of a local
//! module (`export { absent } from './util'`).
//!
//! # Where the answer comes from
//!
//! The clauses are the lowered [`ItemTree`](crate::analysis::item_tree::ItemTree)'s,
//! not a second text walk:
//! [`ImportBinding::imported`](crate::analysis::item_tree::ImportBinding)
//! carries a named import's name and token span, and
//! [`ExportSource::ReExport`](crate::analysis::item_tree::ExportSource) a
//! re-export's. The specifier resolves through [`ModuleGraph`]'s one ladder,
//! and the target's surface is the three-way [`ExportPresence`] query; this
//! module only decides **which** clauses are in scope and how a proven absence
//! is worded and anchored. It never re-derives an export surface from text.
//!
//! # What may report
//!
//! Every condition must hold; any failure is silence, never a guessed
//! accusation:
//!
//! 1. the clause is a **named** import (`import { name }` / `{ name as alias }`)
//!    or a named re-export (`export { name } from './m'`); default/namespace
//!    imports name no member, and a side-effect import binds nothing;
//! 2. the specifier is **relative** (`./`/`../`). A bare package, SDK, HAR/HSP
//!    or JSON import is out of scope (package export surfaces are a separate
//!    follow-up);
//! 3. the specifier resolves to exactly **one** existing source module. No
//!    target means the resolution stage's 4001/4002 already speaks; more than
//!    one is the relative ladder's ambiguity and stays silent; a non-source
//!    target (JSON/resource) is not an ArkTS module;
//! 4. the importer's own parse has no lexical/syntax error (no cascade from a
//!    recovery region);
//! 5. the target's presence answer is
//!    [`ProvenAbsent`](crate::analysis::module_graph::ExportPresence) — which
//!    requires the target's parse, keyed export table and every reachable
//!    `export *` hop to be observable, and fails closed on cycles, chain
//!    bounds, broken targets and ambiguous candidates.
//!
//! # What is deliberately not covered
//!
//! A missing **default** export is TS 1192 (different code and anchor) and is
//! left to a future owner. `export { name }` with no `from` clause is a
//! local-name reference, not another module's surface, and adds no second
//! accusation. Resolving a package's export members, type-only meaning
//! mismatches and conditional exports are outside this rule. All of those
//! answer silence, not a fabricated member error.
//!
//! # Message and anchor
//!
//! TS 2305's message is kept verbatim, including its odd quoting: the
//! specifier is reproduced with double quotes inside single quotes
//! (`Module '"./util"' has no exported member 'absent'.`). The anchor is the
//! **imported-name token** — not the local alias, not the whole clause and not
//! the module string; it is the token a rename edits and an editor underlines.
//!
//! # Where it is published
//!
//! [`crate::analysis::check::diagnostics`] calls [`diagnostics`] inside
//! [`CheckProfile::Semantic`](crate::analysis::check::CheckProfile::Semantic)'s
//! resolution stage and the broader profiles. The LSP publication edge and
//! `hapx check` consume that one pipeline result, so an open document and a
//! closed check target answer the same code, message and byte range. The rule
//! is an error, so the default `--fail-on error` turns it into exit `1`.
//!
//! # Purity
//!
//! Pure over the snapshot's frozen inputs: the pipeline's already-computed
//! parse (lowered here once to an [`ItemTree`](crate::analysis::item_tree::ItemTree)),
//! the target modules' cached parses/semantic summaries, and the module
//! graph's no-provider view. Nothing here reads `std::fs` or appends to a
//! feature layer.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::analysis::diagnostics::{Diagnostic, DiagnosticCode, Severity};
use crate::analysis::item_tree::{ExportSource, ImportedName};
use crate::analysis::module_graph::{ExportPresence, ModuleGraph};
use crate::analysis::query::ParsedFile;
use crate::analysis::snapshot::AnalysisSnapshot;
use crate::base_db::FileId;
use crate::resolution::imports::is_relative;
use crate::syntax::ast::{ItemKind, Module};
use crate::text::TextRange;

/// The shared missing-named-export report for `file_id`.
pub(crate) fn diagnostics(
    snapshot: &AnalysisSnapshot,
    file_id: FileId,
    parsed: &Arc<ParsedFile>,
    graph: &ModuleGraph<'_>,
) -> Vec<Diagnostic> {
    let Some(path) = snapshot.path(file_id) else {
        return Vec::new();
    };
    if !parsed.output.errors.is_empty() {
        return Vec::new();
    }
    // Most files have no local module clause. Refuse them before entering the
    // lowering/import machinery: the rule costs nothing for a file that cannot
    // name another module's export.
    if !has_relative_module_clause(&parsed.output.module) {
        return Vec::new();
    }
    // The pipeline already parsed this file; read the same parse's shared
    // lowering (the memo the module graph and the type stage use) instead of
    // loading the module again or lowering a second copy.
    let lowered = snapshot.lowering_of(parsed);
    let tree = lowered.tree();
    let mut out = Vec::new();
    for binding in &tree.imports {
        let ImportedName::Named { name, .. } = &binding.imported else {
            continue;
        };
        if !is_relative(&binding.specifier) {
            continue;
        }
        let Some(target) = unique_source_target(
            snapshot,
            graph,
            &path,
            &binding.specifier,
            binding.imported_name_range(),
        ) else {
            continue;
        };
        if graph.export_presence(&target, name) == ExportPresence::ProvenAbsent {
            out.push(missing_export(
                &binding.specifier,
                name,
                binding.imported_name_range(),
            ));
        }
    }
    for entry in &tree.exports {
        let ExportSource::ReExport {
            specifier,
            imported,
            imported_range,
        } = &entry.source
        else {
            continue;
        };
        if !is_relative(specifier) {
            continue;
        }
        let Some(target) = unique_source_target(snapshot, graph, &path, specifier, *imported_range)
        else {
            continue;
        };
        if graph.export_presence(&target, imported) == ExportPresence::ProvenAbsent {
            out.push(missing_export(specifier, imported, *imported_range));
        }
    }
    out
}

/// Whether the file has a top-level import/re-export with a relative
/// specifier. It is the cheap gate before the lowering and target reads; a
/// non-relative (package/SDK) clause is out of this rule's scope anyway.
fn has_relative_module_clause(module: &Module) -> bool {
    module.items.iter().any(|item| {
        matches!(item.kind, ItemKind::Import | ItemKind::Export)
            && item.module_path().is_some_and(is_relative)
    })
}

/// The one source module a relative specifier resolves to, or `None` when the
/// target is absent, ambiguous or not an ArkTS module.
///
/// The target is the same file [`ModuleGraph::resolve_specifier`] would pick
/// for every other consumer, but this rule refuses a multi-candidate answer
/// instead of selecting its first entry: a missing-export accusation must not
/// depend on which of two existing files the ladder happened to put first.
fn unique_source_target(
    snapshot: &AnalysisSnapshot,
    graph: &ModuleGraph<'_>,
    from: &Path,
    specifier: &str,
    at: TextRange,
) -> Option<PathBuf> {
    let targets = graph.resolve_specifier_entries_from(from, specifier, at);
    let [target] = targets.as_slice() else {
        return None;
    };
    // A `.json`/resource target has no ArkTS export table. Its named-import
    // semantics are a different question and stay out of this rule.
    snapshot.language_for_path(target)?;
    Some(target.clone())
}

/// TS 2305's message, with the specifier's double quotes reproduced inside the
/// single quotes exactly as the reference renders it.
fn message(specifier: &str, name: &str) -> String {
    format!("Module '\"{specifier}\"' has no exported member '{name}'.")
}

fn missing_export(specifier: &str, name: &str, range: TextRange) -> Diagnostic {
    Diagnostic::new(
        DiagnosticCode::ResolutionMissingNamedExport,
        Severity::Error,
        range,
        message(specifier, name),
    )
}
