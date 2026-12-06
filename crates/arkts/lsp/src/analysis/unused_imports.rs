//! Unused import bindings: `'{name}' is declared but its value is never read.`
//! (TypeScript 6133), one **warning** per binding.
//!
//! # The rule
//!
//! A binding is *used* when the file contains an occurrence that
//!
//! 1. is a **reference** in the syntax ([`crate::analysis::syntax_role`],
//!    an expression name, a type name, a local re-export specifier,
//!    a heritage callee, a decorator — never a declaration name, a property
//!    key, a member name, a write target or the clause's own tokens);
//! 2. sits in a namespace the binding occupies — an ordinary clause binds
//!    `VALUE | TYPE`, a `type`-modified clause binds `TYPE` only
//!    ([`ImportBinding::space`]). A **local re-export** is the one occurrence
//!    the space test does not narrow: `export { A }` and `export type { A }`
//!    both read the local binding they name ([`local_reexport_specifiers`]);
//!    and
//! 3. **resolves to this very binding**: [`lookup_symbol`] walks the
//!    occurrence's scope chain, and the answer must be a
//!    [`SymbolKind::Import`] symbol whose `identity` is the binding's
//!    `binding_range`.
//!
//! Rule 3 keeps shadowing honest: a same-named parameter, local or nested
//! function resolves to that declaration and the outer import stays unused. A
//! **module-level** redeclaration is the one case the scope chain cannot answer
//! — both are siblings in one symbol list and [`lookup_symbol`] returns the
//! first, the import — so rule 3 also makes the import lose to a same-named
//! sibling in the module scope that occupies the occurrence's namespace (see
//! [`claim`]). That is item 6 applied at module scope: `import { T };
//! let T = 1;` and the same plus a later `T;` used to disagree purely on
//! whether the redeclaring binding was itself read. The binder reports the
//! conflict separately as TS 3005.
//!
//! Rule 1 keeps a same-spelled *text* token honest: `config.UIAbility`,
//! `{ UIAbility: 1 }` and `class C { UIAbility = 1 }` name something else, and
//! the import syntax is never its own use.
//!
//! Nothing here searches text. The identity is the binder's
//! ([`crate::analysis::scope::bind_parsed`]), the space of an occurrence is the
//! CST-derived [`NamespaceIndex`], and the clause table comes from the crate's
//! only import-clause reader (`import_clause`, through
//! [`file_import_bindings`]) — the table the binder itself read, so the two
//! cannot disagree about an alias or a token span.
//!
//! # What this rule cannot decide
//!
//! Three shapes are **false negatives** — a dead binding the rule does not
//! report — pinned as they stand by
//! `tests/analysis/unused_import_diagnostic.rs`:
//!
//! * **a type name the binder does not bind**: a mapped type's `as` clause and
//!   an `infer` clause declare `K`/`P`/`U` with no symbol, so a later reference
//!   resolves to a same-named import and clears it. The rule sees the
//!   declaration ([`crate::analysis::syntax_role`] refuses it); the reference is
//!   the binder's to resolve;
//! * **a type alias's own type parameters**: `bind_parameters` reads them from
//!   an [`Item::signature`](crate::syntax::ast::Item), and only a function or
//!   method has one, so `type F<T> = T` binds no `T` (pre-existing binder
//!   behaviour);
//! * **a `for … of/in` assignment target**: `for (x.y of xs)` writes through a
//!   member expression, so `x` is a genuine read, but a flat for-header run
//!   cannot tell a write target from a read
//!   ([`crate::analysis::syntax_role`]'s `for_header_role`).
//!
//! Three further edges are deliberate, not defects:
//!
//! * `import { from } from './m'` binds nothing and is never reported: the
//!   clause reader reads a `from` before `}` as the end of the specifier list;
//! * `import { T as }` still reports `T`: the dangling `as` has no name, so the
//!   reader binds the imported-name token as the local alias;
//! * a destructuring **declaration** target (`const { T } = source`) is a new
//!   local of that name and never clears the import.
//!
//! A destructuring-assignment target (`({ T } = o)`, `[T] = a`) is **not** one
//! of these edges: it is an ordinary reference that must already exist (TS 2304
//! otherwise), so it clears the import. Pinned by
//! `the_clause_reader_edges_are_pinned`.
//!
//! # One role reader
//!
//! The declaration-versus-read judgement belongs to
//! [`crate::analysis::syntax_role`]; this rule reads exactly
//! [`SyntaxRole::Reference`], "the syntax proves this token is a read". The
//! classifier keeps the flat-run readers this rule grew for (the
//! ArkUI leading-dot element, an enum member's initializer, a `for`-header
//! right-hand side, a heritage clause, an export clause, a decorator), so only
//! a proven read claims a binding and an undecidable position leaves the
//! warning in place.
//!
//! # Shape of the analysis
//!
//! One pass over the file's identifier occurrences ([`for_each_reference`]),
//! then one report per binding nothing claimed. Each token is classified from
//! its **parent node** alone ([`crate::analysis::syntax_role::role_of_child`]),
//! so nothing is cached per literal and a large literal is answered in one
//! linear pass. The pass is pure; ordering and deduplication belong to
//! [`crate::analysis::diagnostics::finalize`].
//!
//! **Fail closed**: an undecidable syntax role and an unbound binding both
//! leave the warning in place. The clause reader is **tolerant**: it binds every
//! specifier it did read, so `import { ns` and `import { ns, ` both bind and
//! report `ns`; only a clause it cannot read at all binds nothing.
//!
//! # Reference
//!
//! The rule, code and anchor come from the issue's TypeScript reference (6133,
//! the `noUnusedLocals` family): one report per binding, on the **local binding
//! token**, never on the statement or a used sibling specifier. Severity is
//! [`Severity::Warning`]. Extending the family to locals, parameters, private
//! members and exports is out of scope; those need
//! declaration-kind-specific reachability, and the auto-removing code action is
//! a separate issue.

use crate::analysis::diagnostics::{Diagnostic, DiagnosticCode, Severity};
use crate::analysis::item_tree::{
    ImportBinding, SymbolSpaces, export_clause, file_import_bindings,
};
use crate::analysis::namespace::NamespaceIndex;
use crate::analysis::scope::{Scope, lookup_symbol};
use crate::analysis::symbol::{Namespace, SymbolKind};
use crate::analysis::syntax_role::for_each_reference;
use crate::syntax::green::{GreenElement, GreenNode};
use crate::syntax::kind::SyntaxKind;
use crate::text::{TextPosition, TextRange};

/// One **warning** per import binding of `green` that nothing in the file reads,
/// in source order: the reference's TS 6133 anchored on the local binding
/// token.
///
/// `scope` is the file's bound module scope ([`crate::analysis::scope::bind_parsed`]);
/// it is the only source of occurrence identity, so a binding the binder did
/// not bind can never be reported. The result feeds the pipeline's
/// [`finalize`](crate::analysis::diagnostics::finalize) unchanged: this stage
/// neither sorts nor dedupes.
pub fn unused_import_diagnostics(green: &GreenNode, scope: &Scope) -> Vec<Diagnostic> {
    let bindings = file_import_bindings(green);
    if bindings.is_empty() {
        return Vec::new();
    }
    let namespaces = NamespaceIndex::build(green);
    let local_reexports = local_reexport_specifiers(green);
    let mut used = vec![false; bindings.len()];
    for_each_reference(green, &namespaces, |name, range| {
        claim(
            &bindings,
            &mut used,
            scope,
            &namespaces,
            &local_reexports,
            name,
            range,
        );
    });
    bindings
        .iter()
        .zip(used)
        .filter(|(_, used)| !used)
        .map(|(binding, _)| {
            Diagnostic::new(
                DiagnosticCode::DeclarationUnusedImport,
                Severity::Warning,
                binding.binding_range,
                format!(
                    "'{}' is declared but its value is never read.",
                    binding.binding
                ),
            )
        })
        .collect()
}

/// Mark every binding `name` at `range` claims as used, if the occurrence's own
/// scope chain answers this binding and the binding occupies the occurrence's
/// namespace — or the occurrence is a **local re-export specifier**, which
/// reads the binding's own meaning regardless of the clause's space.
fn claim(
    bindings: &[ImportBinding],
    used: &mut [bool],
    scope: &Scope,
    namespaces: &NamespaceIndex,
    local_reexports: &[TextRange],
    name: &str,
    range: TextRange,
) {
    let position = TextPosition::from(u32::from(range.start()));
    let namespace = namespaces.namespace_at(position);
    // The occurrence's own binding decides. The scope answers the import
    // symbol when nothing inner shadows it; a parameter, a local, a nested
    // function or a class member answers itself and names something else.
    let Some(symbol) = lookup_symbol(scope, position, name, namespace) else {
        return;
    };
    if symbol.kind != SymbolKind::Import {
        return;
    }
    // A **module-level** declaration of the import's own name is the one
    // shape where rule 3 needs a second sentence. Nested shadowing is already
    // handled by the scope chain above: a parameter, a local or a nested
    // function answers itself and the import symbol is never reached. At module
    // scope both declarations are siblings in one symbol list, and
    // `lookup_symbol` returns the first — the import, which comes first in
    // source order. So an occurrence would count for the import even though
    // the name does not belong to it.
    //
    // The decision: a module-level redeclaration resolves to the
    // **redeclaration**, so the import stays unused. That is item 6's
    // own rule applied at module scope — "a same-named parameter or local must
    // not make the outer import count as used" — and it is what makes the
    // verdict *consistent*: `import { T }; let T = 1;` and
    // `import { T }; let T = 1; T;` used to disagree, because only the second
    // had an occurrence for the import to claim. The binder already reports the
    // conflict as TS 3005 (`Scope::errors`); this rule keeps the warning
    // rather than papering over it.
    if scope.symbols_at(position).any(|candidate| {
        candidate.name == name
            && candidate.kind != SymbolKind::Import
            && candidate.kind.accepts(namespace)
    }) {
        return;
    }
    for (slot, binding) in bindings.iter().enumerate() {
        if used[slot] || binding.binding != name {
            continue;
        }
        // The clause's own tokens are never its own use: the alias token is
        // the binding's declaration and, in `import { A as B }`, the
        // imported-name token spells the *target's* name.
        if binding.binding_range == range || binding.imported_name_range() == range {
            continue;
        }
        // A **local re-export** (`export { A }`, `export type { A }`) reads
        // the local binding it names whatever space the export clause writes
        // in. The clause's `type` modifier is not type-annotation syntax, so
        // `NamespaceIndex` places `A` in value space; a `type`-modified import
        // binds type space only, and the namespace filter below would drop the
        // one occurrence that keeps the binding alive. A re-export
        // publishes whatever meaning the local binding has, so this is not a
        // `type`-only special case: `export { A }` of a type-only binding and
        // `export type { A }` of a value binding are the same judgement.
        if !local_reexports.contains(&range) && !binding.space.contains(space_of(namespace)) {
            continue;
        }
        if symbol.identity == binding.binding_range {
            used[slot] = true;
        }
    }
}

/// The name tokens of every **local** `export { … }` list in `green`: the
/// clause writes no module specifier, so each name reads a binding of this
/// file rather than another module's export.
///
/// The crate's only export-clause reader
/// ([`export_clause`](crate::analysis::item_tree::export_clause)) supplies the
/// ranges; this function only pairs each top-level `export` node with its own
/// byte span, exactly as [`file_import_bindings`] does for imports. A
/// `export { A } from 'm'` clause has a specifier and is deliberately not
/// collected: its specifiers name the *other* module, not a local binding.
fn local_reexport_specifiers(green: &GreenNode) -> Vec<TextRange> {
    let mut ranges = Vec::new();
    let mut offset = TextPosition::default();
    for child in green.children() {
        let start = offset;
        offset += child.text_len();
        if let GreenElement::Node(node) = child
            && node.kind() == SyntaxKind::ExportDeclaration
            && let Some(clause) = export_clause(&node, start)
            && clause.specifier_range.is_none()
        {
            ranges.extend(clause.names.iter().map(|name| name.name_range));
        }
    }
    ranges
}

/// The [`SymbolSpaces`] a namespace occupies.
fn space_of(namespace: Namespace) -> SymbolSpaces {
    match namespace {
        Namespace::Type => SymbolSpaces::TYPE,
        Namespace::Value => SymbolSpaces::VALUE,
    }
}
