//! High-confidence **unresolved identifier** reports.
//!
//! An unresolved identifier is a report that accuses a *name* rather than
//! describing a file, so this module makes the accusation provable or stays
//! silent. It is the only producer of [`DiagnosticCode::CannotFindName`] in
//! the crate.
//!
//! # Where the answer comes from
//!
//! Resolution, never text: the verdict is
//! [`crate::analysis::scope::resolve_name`], the binder layer's
//! namespace-aware walk over the scopes [`bind_parsed`] opened, and the
//! occurrences come from the crate's one structural reference reader
//! ([`for_each_reference`], shared with the unused-import rule).
//!
//! # The envelope: what may be reported
//!
//! A value-namespace occurrence is reported **only** while every condition
//! holds; any failure makes the whole file answer empty (fail closed), not just
//! that occurrence:
//!
//! 1. the snapshot can answer for the file at all (text and parse config);
//! 2. the file is not an SDK-owned declaration — that publication gate stays
//!    with the callers ([`crate::features::diagnostics::internal_diagnostics`]
//!    and the project checker's target enumeration);
//! 3. the language mode is not JavaScript (no annotation layer, and its global
//!    surface is not modelled here);
//! 4. the **ambient surface is fully observed**:
//!    [`AnalysisSnapshot::sdk_ambient_complete`] **and** at least one ambient
//!    candidate was recorded
//!    ([`crate::resolution::sdk::SdkModel::ambient_index`]'s
//!    `discovery().candidates`). A server with no SDK observes an empty surface
//!    that is trivially "complete" and says nothing about `console`;
//! 5. no reported name is on that observed ambient surface
//!    ([`SdkModel::ambient_index`] answers `None` for it);
//! 6. **no project-owned declaration file is among the published inputs**: an
//!    application `.d.ets`/`.d.ts` is an ambient source a per-file answer
//!    cannot see;
//! 7. the file is **module-shaped** (a top-level `import` or `export`): script
//!    globals are merged across the program and cannot be proved per file;
//! 8. the parse carries **no lexical or syntax error** and the binder reported
//!    **no error**: a recovery region has no trustworthy scope structure;
//! 9. the file contains **no `with` statement** (its names resolve through an
//!    object analysis does not model);
//! 10. the occurrence is in the **value** namespace (the narrower
//!     function-signature type envelope is below);
//! 11. the occurrence is **outside every class/struct/interface/enum/
//!     enum-member/namespace/module/field/annotation declaration**, nested
//!     members included: those bodies are not lookup scopes
//!     ([`crate::analysis::scope::scope_chain`]), so a sibling member would
//!     read as unbound while the reference calls it legal;
//! 12. [`resolve_name`] says [`NameVerdict::Missing`] for the occurrence's own
//!     position — `Indeterminate` (only the other namespace answers) belongs to
//!     [`DiagnosticCode::TypeOnlyValueUse`], so one occurrence is never accused
//!     twice;
//! 13. [`binds_name_anywhere`] says the name is bound **nowhere** in the
//!     file's binder forest, members included. This guards binding shapes whose
//!     position-aware lookup the binder may not open (a loop head, a `catch`
//!     parameter, a destructured target, a later block binding): a name bound
//!     somewhere is a name this rule stays silent about.
//!
//! # What is deliberately not covered (and stays silent)
//!
//! Type-namespace occurrences outside ordinary top-level function signatures;
//! import-alias *targets* (a missing exported member belongs to the resolution
//! stage's "has no exported member" family); `enum` and `namespace` bodies and
//! any member body of a class-like declaration, including ArkUI `build()` and
//! property initializers; script-shaped documents; `with` bodies; recovery
//! regions; JavaScript; an unobserved or incomplete SDK ambient surface;
//! project-owned declaration files; every suggestion-shaped variant of the
//! message (TS 2552). The three TS 2304 observations in
//! `tests/reference/types/type_baseline.json` are member-body or script-shaped
//! ArkUI forms, so they remain false negatives by design: against that baseline
//! this rule reports **agree 0, false positives 0, false negatives 3**. The
//! message and anchor are the ones those records measure —
//! `Cannot find name '<name>'.` over exactly the name token. The full boundary
//! and follow-ups are registered in `docs/arkts-lsp.md`.
//!
//! # Function signature types
//!
//! Unknown type names in top-level function signatures use the same binder
//! verdict and occurrence reader. Their negative global proof requires an
//! observed complete SDK **name index** and a complete project inventory;
//! member bootstrap completeness is not a name-absence condition. Other
//! scripts and global/UMD augmentations are checked against a cached superset
//! of identifier names, which may suppress a true report but cannot turn an
//! observed declaration into an accusation. Unpublished open buffers, JS/JSDoc
//! sources and escaped identifiers stay unproven; intrinsic types and
//! mapped/infer/conditional/nested callable types are excluded until the shared
//! binder represents their binding rules.
//!
//! # Where it is published
//!
//! Through the shared check pipeline: [`crate::analysis::check::diagnostics`]
//! calls this module under [`CheckProfile::Full`](crate::analysis::check::CheckProfile::Full)
//! and merges the reports before `finalize`, and the LSP publication entry
//! ([`crate::features::diagnostics::internal_diagnostics`]) consumes that
//! result unchanged. `hapx check` runs the same pipeline, so an open document
//! and a closed check target answer the same 2304 code, message and UTF-16
//! range. Narrower profiles (`semantic`, `syntax`) do not carry
//! it: name resolution is only provable against the surfaces `Full` observed
//!
//! # Purity
//!
//! Pure over the snapshot's frozen inputs: one cached parse, one bind, one
//! namespace index, no provider read and no filesystem access. The result
//! feeds [`finalize`](crate::analysis::diagnostics::finalize) unchanged; this
//! module neither sorts nor dedupes.
//!
//! [`SdkModel::ambient_index`]: crate::resolution::sdk::SdkModel::ambient_index

use std::sync::Arc;

use crate::analysis::diagnostics::{Diagnostic, DiagnosticCode, Severity};
use crate::analysis::namespace::NamespaceIndex;
use crate::analysis::scope::{NameVerdict, Scope, binds_name_anywhere, resolve_name};
use crate::analysis::semantics::Semantics;
use crate::analysis::snapshot::AnalysisSnapshot;
use crate::analysis::symbol::{Namespace, Symbol, SymbolKind};
use crate::analysis::syntax_role::{for_each_reference, is_module_shape};
use crate::base_db::FileId;
use crate::syntax::SyntaxKind;
use crate::syntax::ast::ItemKind;
use crate::syntax::config::LanguageMode;
use crate::syntax::green::{GreenElement, GreenNode};
use crate::text::{TextPosition, TextRange};

/// The declaration ranges this rule refuses to resolve an occurrence inside.
///
/// These are the kinds whose bodies the binder hangs on [`Symbol::children`]
/// instead of opening a [`Scope`] for
/// ([`crate::analysis::scope::scope_chain`]), which makes them the shapes where
/// "nothing on the lookup path binds this" is simply not the same fact as
/// "nothing binds this": a sibling enum member, a class property or an ArkUI
/// `build()` body all name neighbours the reference resolves. The list is
/// therefore an exclusion list built from the binder's own symbols, not a
/// whitelist of shapes this rule understands.
const UNPROVED_MEMBER_BODIES: &[SymbolKind] = &[
    SymbolKind::Class,
    SymbolKind::Struct,
    SymbolKind::Interface,
    SymbolKind::Annotation,
    SymbolKind::Enum,
    SymbolKind::EnumMember,
    SymbolKind::Namespace,
    SymbolKind::Module,
    SymbolKind::Field,
];

/// Every unresolved-identifier report for `file_id`, empty unless the whole
/// envelope above holds for the file.
///
/// An empty answer means either "nothing is provably unbound" or "this file is
/// outside the envelope" — the two are deliberately indistinguishable, because
/// a consumer outside the publication edge must never read a silent file as a
/// proved-clean one. The caller applies the SDK-owned-document gate; this
/// function applies the rest, in the order cheapest first.
pub fn diagnostics(snapshot: &AnalysisSnapshot, file_id: FileId) -> Vec<Diagnostic> {
    let Some((values_complete, types_complete)) = envelope(snapshot, file_id) else {
        return Vec::new();
    };
    let Some(parsed) = snapshot.parse_id(file_id) else {
        return Vec::new();
    };
    let semantics = snapshot.semantics();
    let scope = semantics.binding_scope_of_parsed(&parsed);
    let namespaces = NamespaceIndex::build(&parsed.output.green);
    diagnostics_with_shared_facts(
        snapshot,
        file_id,
        &parsed,
        &scope,
        &semantics,
        &namespaces,
        (values_complete, types_complete),
    )
}

/// The fail-closed completeness envelope for unresolved-name publication.
pub(crate) fn envelope(snapshot: &AnalysisSnapshot, file_id: FileId) -> Option<(bool, bool)> {
    let parse_config = snapshot.parse_config(file_id)?;
    if parse_config.language_mode == LanguageMode::JavaScript {
        return None;
    }
    // A negative name lookup needs the complete declaration-name index, not
    // every member/alias dependency to have been bootstrapped into inputs.
    // Keep the historical stronger envelope for value occurrences.
    let observed = snapshot.sdk.ambient_index().discovery().candidates > 0;
    let values_complete = observed
        && snapshot.sdk_ambient_complete()
        && !snapshot
            .inputs()
            .file_paths()
            .any(|path| !snapshot.sdk.owns_declaration_file(path) && is_declaration_name(path));
    let types_complete = observed
        && snapshot.sdk.ambient_index().is_complete()
        && snapshot.project_inputs_complete()
        && !snapshot.documents().iter().any(|doc| {
            crate::text::uri_to_path(doc.uri()).is_none_or(|path| {
                !snapshot.sdk.owns_declaration_file(&path)
                    && snapshot.language_for_path(&path).is_some()
                    && snapshot.file_input(&path).is_none()
            })
        });
    if !values_complete && !types_complete {
        return None;
    }
    Some((values_complete, types_complete))
}

/// [`diagnostics`] with the caller's one request-scoped semantic facts.
pub(crate) fn diagnostics_with_shared_facts(
    snapshot: &AnalysisSnapshot,
    file_id: FileId,
    parsed: &Arc<crate::analysis::query::ParsedFile>,
    scope: &Scope,
    semantics: &Semantics<'_, '_>,
    namespaces: &NamespaceIndex,
    completeness: (bool, bool),
) -> Vec<Diagnostic> {
    let (values_complete, types_complete) = completeness;
    if !parsed.output.errors.is_empty() {
        return Vec::new();
    }
    if !is_module_shape(&parsed.output.module) {
        return Vec::new();
    }
    if contains_dynamic_scope(&parsed.output.green) {
        return Vec::new();
    }
    let escaped_identifiers = parsed.output.green.tokens().iter().any(|token| {
        token.kind() == SyntaxKind::Token(crate::syntax::TokenKind::Ident)
            && token.text().contains('\\')
    });
    if !scope.errors.is_empty() {
        return Vec::new();
    }
    let inside_member_body = unproved_member_bodies(scope);
    let ambient = snapshot.sdk.ambient_index();
    let unproved_types = unproved_type_regions(&parsed.output.green);
    let graph = semantics.graph();
    let mut reports = Vec::new();
    for_each_reference(&parsed.output.green, namespaces, |name, range| {
        // `$$this` is the ArkUI two-way-binding spelling of `this`, not a
        // lexical name this rule may accuse.
        if crate::analysis::arkui::is_two_way_this(name) {
            return;
        }
        let position = TextPosition::from(u32::from(range.start()));
        let namespace = namespaces.namespace_at(position);
        if namespace == Namespace::Value && !values_complete
            || namespace == Namespace::Type && !types_complete
        {
            return;
        }
        // Type references are proved only in ordinary top-level function
        // signatures. Alias/mapped/infer binders remain outside this envelope.
        if namespace == Namespace::Type
            && (escaped_identifiers
                || is_intrinsic_type(name)
                || unproved_types
                    .iter()
                    .any(|region| region.contains(position))
                || !parsed.output.module.items.iter().any(|item| {
                    item.kind == ItemKind::Function
                        && item.range.contains(position)
                        && item.body_range.is_some_and(|body| position < body.start())
                }))
        {
            return;
        }
        // Gate 11.
        if inside_member_body
            .iter()
            .any(|body| body.contains(position))
        {
            return;
        }
        // Gates 12 and 13, in that order: the occurrence's own lookup path,
        // then the whole binder forest.
        if resolve_name(scope, position, name, namespace) != NameVerdict::Missing {
            return;
        }
        if binds_name_anywhere(scope, name, namespace) {
            return;
        }
        // Gate 5, last because it is the only one that touches the SDK's data.
        if ambient.get(name).is_some() {
            return;
        }
        if namespace == Namespace::Type && project_may_bind_type(snapshot, graph, file_id, name) {
            return;
        }
        reports.push(Diagnostic::new(
            DiagnosticCode::CannotFindName,
            Severity::Error,
            range,
            format!("Cannot find name '{name}'."),
        ));
    });
    reports
}

/// These names are grammar-level types, not references to declarations.
fn is_intrinsic_type(name: &str) -> bool {
    matches!(
        name,
        "any"
            | "unknown"
            | "never"
            | "void"
            | "undefined"
            | "null"
            | "number"
            | "string"
            | "boolean"
            | "bigint"
            | "symbol"
            | "object"
            | "this"
            | "intrinsic"
    )
}

/// Nested type binders not modelled by the ordinary function binder cannot
/// prove an unresolved name. Keep their whole regions outside the new rule.
fn unproved_type_regions(root: &GreenNode) -> Vec<TextRange> {
    let mut regions = Vec::new();
    let mut stack = vec![(root.clone(), 0u32)];
    while let Some((node, start)) = stack.pop() {
        if matches!(
            node.kind(),
            SyntaxKind::ConditionalType
                | SyntaxKind::MappedType
                | SyntaxKind::InferType
                | SyntaxKind::FunctionType
                | SyntaxKind::ConstructorType
                | SyntaxKind::TypeLiteral
        ) {
            regions.push(TextRange::new(
                start.into(),
                (start + u32::from(node.text_len())).into(),
            ));
            continue;
        }
        let mut offset = start;
        for child in node.children() {
            if let GreenElement::Node(inner) = &child {
                stack.push((inner.clone(), offset));
            }
            offset += u32::from(child.text_len());
        }
    }
    regions
}

/// A token-name superset deliberately includes uses and module-local names:
/// it can suppress a report, but never miss a global declaration. This also
/// handles global augmentations whose declaration syntax the parser recovers.
/// No query-time IO or project re-lex is needed: the semantic cache owns the
/// sorted spellings for each immutable parse.
fn project_may_bind_type(
    snapshot: &AnalysisSnapshot,
    graph: &crate::analysis::ModuleGraph<'_>,
    current: FileId,
    name: &str,
) -> bool {
    snapshot
        .inputs()
        .file_paths()
        .filter(|path| {
            !snapshot.sdk.owns_declaration_file(path)
                && snapshot.language_for_path(path).is_some()
                && snapshot.file_id_for_path(path) != Some(current)
        })
        .any(|path| {
            graph.load(path).is_none_or(|module| {
                matches!(
                    module.document.language(),
                    crate::text::LanguageKind::JavaScript
                ) || module
                    .identifier_names
                    .iter()
                    .any(|name| name.contains('\\'))
                    || module.may_contribute_globals
                        && module
                            .identifier_names
                            .binary_search_by(|held| held.as_str().cmp(name))
                            .is_ok()
            })
        })
}

/// Whether `path`'s file name is one of the two TypeScript declaration
/// suffixes the program treats as ambient sources.
fn is_declaration_name(path: &std::path::Path) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    name.ends_with(".d.ets") || name.ends_with(".d.ts")
}

/// Whether the CST contains a `with` statement anywhere.
///
/// Iterative for the same reason [`for_each_reference`] is: the tree is
/// lossless and arbitrarily deep. A `with` body resolves its bare names against
/// an object literal's properties, which analysis does not model, so its
/// occurrences are outside the envelope and the answer for the whole file is
/// empty rather than partial.
fn contains_dynamic_scope(green: &GreenNode) -> bool {
    let mut stack: Vec<GreenNode> = vec![green.clone()];
    while let Some(node) = stack.pop() {
        for child in node.children() {
            if let GreenElement::Node(inner) = child {
                if inner.kind() == SyntaxKind::WithStatement {
                    return true;
                }
                stack.push(inner);
            }
        }
    }
    false
}

/// Every range this rule will not resolve inside, collected from the binder's
/// own symbol forest (a declaration's range covers its whole body, and a
/// member's range covers the member).
fn unproved_member_bodies(scope: &Scope) -> Vec<TextRange> {
    fn walk(scope: &Scope, out: &mut Vec<TextRange>) {
        for symbol in &scope.symbols {
            push_member_bodies(symbol, out);
        }
        for child in &scope.child_scopes {
            walk(child, out);
        }
    }
    let mut out = Vec::new();
    walk(scope, &mut out);
    out
}

/// Record `symbol`'s own body when its kind is one this rule does not resolve
/// inside, then descend into its members: a namespace inside a class is excluded
/// twice over, and a member's range is what makes a sibling reference invisible.
fn push_member_bodies(symbol: &Symbol, out: &mut Vec<TextRange>) {
    if UNPROVED_MEMBER_BODIES.contains(&symbol.kind) {
        out.push(symbol.range);
    }
    for child in &symbol.children {
        push_member_bodies(child, out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::scope::bind_parsed;
    use crate::syntax::ast::Module;

    /// The module-shape test is the file's own item projection: an `import`
    /// makes it a module, a lone declaration does not.
    fn module_of(items: Vec<crate::syntax::ast::Item>) -> Module {
        Module {
            items,
            folds: Vec::new(),
            dynamic_imports: Vec::new(),
        }
    }

    /// A symbol with no declarations behind it: the module-shape test is about
    /// the item projection, so the spans are placeholders.
    fn item(kind: ItemKind, is_export: bool) -> crate::syntax::ast::Item {
        crate::syntax::ast::Item {
            kind,
            name: None,
            name_range: None,
            range: TextRange::empty(TextPosition::from(0u32)),
            body_range: None,
            is_export,
            decorators: Vec::new(),
            members: Vec::new(),
            import_names: Vec::new(),
            export_names: Vec::new(),
            module_specifier: None,
            signature: None,
        }
    }

    #[test]
    fn module_shape_requires_a_module_item() {
        assert!(is_module_shape(&module_of(vec![item(
            ItemKind::Import,
            false
        )])));
        assert!(is_module_shape(&module_of(vec![item(
            ItemKind::Export,
            false
        )])));
        assert!(is_module_shape(&module_of(vec![item(
            ItemKind::ExportAssignment,
            false
        )])));
        assert!(is_module_shape(&module_of(vec![item(
            ItemKind::Function,
            true
        )])));
        // A script: declarations only, nothing exported or imported.
        assert!(!is_module_shape(&module_of(vec![item(
            ItemKind::Function,
            false
        )])));
        assert!(!is_module_shape(&module_of(Vec::new())));
    }

    /// The exclusion list is collected from the binder's own forest, so a real
    /// bound file decides it: the struct body and its member are invisible
    /// territory, a function body is not.
    #[test]
    fn member_body_exclusions_come_from_the_bound_symbols() {
        let parsed = crate::syntax::parse(
            "export struct Widget { @State label: string }\nexport function run() { return 1; }\n",
        );
        let scope = bind_parsed(&parsed);
        let bodies = unproved_member_bodies(&scope);
        assert!(
            !bodies.is_empty(),
            "the bound struct and its field contribute ranges, got {bodies:?}"
        );
        let label = TextPosition::from(29u32);
        assert!(
            bodies.iter().any(|body| body.contains(label)),
            "a position inside the struct body is excluded: {bodies:?}"
        );
        let inside_function = TextPosition::from(72u32);
        assert!(
            !bodies.iter().any(|body| body.contains(inside_function)),
            "a function body is a lookup scope this rule does read: {bodies:?}"
        );
    }

    #[test]
    fn dynamic_scope_detection_finds_a_nested_with_statement() {
        let parsed = crate::syntax::parse("import { a } from 'm';\nwith ({}) { let x = 1; }\n");
        assert!(
            contains_dynamic_scope(&parsed.green),
            "a `with` body's names resolve through an object this rule does not model"
        );
        let plain =
            crate::syntax::parse("import { a } from 'm';\nexport function f() { return 1; }\n");
        assert!(!contains_dynamic_scope(&plain.green));
    }
}
