//! Reference-confirmed duplicate-member rules for **type bodies**: interface
//! declarations and type literals (gap plan §7 item 10).
//!
//! TypeScript resolves a duplicated type-body member differently from a
//! duplicated object-literal expression member. [`TyInterner::type_literal`](crate::analysis::ty::TyInterner::type_literal)
//! carries the type-identity half (first occurrence wins); this module carries
//! the diagnostics half:
//!
//! * **2300** `Duplicate identifier '{name}'.` — anchored on the name token of
//!   **every** member sharing the name;
//! * **2717** `Subsequent property declarations must have the same type. …`
//!   (two spaces after the sentence period) — anchored on the later property's
//!   name token.
//!
//! The rules read the lossless CST rather than the
//! [`crate::syntax::ast::Item`] outline: only the
//! CST carries a member's type annotation and optionality marker, and a type
//! literal never reaches the outline (`ItemKind::TypeAlias` has no members).
//!
//! # Probe-confirmed bounds on the implementation
//!
//! Every shape below was probed against the DevEco 26.0.0.821 TypeScript 4.9.5
//! (`tests/reference/types/type_baseline.json`);
//! `tests/analysis/type_members.rs` locks the resulting records.
//!
//! 1. **2300 fires on every member of a group whose first member is a property
//!    signature.** A group whose first member is a method or an accessor
//!    behaves differently: `x(): void; x(): void` and accessor pairs are
//!    silent, and `x(): void; x: number` reports only 2717. Those groups are
//!    left silent here — a missing report, never a fabricated one. See
//!    [`COVERAGE`].
//! 2. **2717 compares types, not text.** `type A = number; interface I { x: A;
//!    x: number }` is silent for 2717, so 2717 is restricted to annotations
//!    whose rendered type is provably the annotation itself (the
//!    [`PRIMITIVE_TYPE_NAMES`] set with `[]` suffixes).
//! 3. **Modifiers add 2687; they do not change 2300.** 2687 (identical
//!    modifiers) is not implemented, and an optional later member renders as
//!    `{type} | undefined`, so 2717 is skipped for optional members rather than
//!    guessing its text.
//! 4. **Index, call and construct signatures are not property members.**
//!    Duplicated index signatures are 2374, duplicated call/construct
//!    signatures are silent (overloads); all three are skipped here, which also
//!    keeps `[k: string]: T` from being read as a property named `k`.
//! 5. **Expression object literals are a different family** (1117/2300/1119/
//!    1118 as appropriate). This module never visits an `ObjectExpression`'s
//!    member list; a type literal written in a *member annotation* is a type
//!    body and is visited.
//! 6. **Declaration merging is not covered:** the members live in different
//!    bodies and merge through the symbol table, so the shape stays silent.
//! 7. **2300 prints the property value, 2717 the name as written.** `type T =
//!    { 1: number; '1': string }` reports `Duplicate identifier '1'.` but
//!    `Property ''1''`; both spellings are reproduced.
//! 8. **Quoted and numeric member names are covered** (the parser follow-up
//!    made member-position literal names `FieldDeclaration` names); quoted and
//!    unquoted spellings of one name are one property.
//!
//! # What is not implemented (and why)
//!
//! [`COVERAGE`] lists every probe-confirmed shape this module deliberately
//! leaves open, with the reason. Nothing in the list can produce a *wrong*
//! diagnostic: the unimplemented cases need type identity, a cross-declaration
//! symbol table, or a name-range model the outline does not have.

use std::collections::HashMap;

use crate::analysis::diagnostics::{Diagnostic, DiagnosticCode, Severity};
use crate::analysis::type_body::{Member, MemberRole, body_members, is_member_body_node};
use crate::syntax::{GreenElement, GreenNode};
use crate::text::TextPosition;

/// Covered / uncovered shapes, one line per probe-verified rule. Kept next to
/// the implementation so the boundary is auditable without rerunning the
/// probes.
pub const COVERAGE: &[&str] = &[
    "covered: 2300 on every member when the first member is a property signature",
    "covered: 2717 against the first member's type for keyword-typed non-optional properties",
    "covered: interface bodies, type literals in aliases and in any type annotation",
    "covered: `readonly` as a member modifier and as a member name, plus string/number member names",
    "covered: the `async`/`accessor`/`in`/`export` member modifiers stay out of the member name ()",
    "covered: quoted and numeric interface member names (parser follow-up: member-position literal names)",
    "covered: a type literal in an object-literal method's annotation ( structured the member nodes)",
    "uncovered: non-property-first groups ([method, property] 2717, [accessor, accessor] 2300)",
    "uncovered: 2717 for non-keyword types (references, unions, tuples, Array<T>, object literals)",
    "uncovered: 2717 for optional members (`T | undefined` rendering)",
    "uncovered: 2687 for differing member modifiers (optional / readonly)",
    "uncovered: declaration merging across two interface bodies",
    "uncovered: members without an annotation (`x; x`, or an unrecoverable one)",
    "uncovered: 2374 for duplicated index signatures, overload-only call/construct signatures",
    "uncovered: the expression object literal family (1117 / 1118 / 1119 / 2300)",
];

/// Type names whose `typeToString` rendering is exactly the written
/// annotation, so a text comparison decides type
/// equality correctly. `boolean` is the union `true | false` and is still a
/// single distinct type; every pair in this list denotes different types.
/// `[]` suffixes are allowed because `number[]` renders as `number[]`.
const PRIMITIVE_TYPE_NAMES: [&str; 14] = [
    "any",
    "unknown",
    "never",
    "void",
    "undefined",
    "null",
    "boolean",
    "number",
    "bigint",
    "string",
    "symbol",
    "object",
    "true",
    "false",
];

/// Duplicate-member diagnostics for every interface body and type literal in
/// `green`. `source` must be the text `green` was parsed from (byte ranges are
/// absolute offsets into it).
pub fn duplicate_member_diagnostics(source: &str, green: &GreenNode) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    // Explicit work stack: a CST can be arbitrarily deep (only lowering is
    // depth-capped), and this walk must stay total.
    let mut stack = vec![(green.clone(), TextPosition::default())];
    while let Some((node, start)) = stack.pop() {
        if is_member_body_node(node.kind()) {
            check_body(source, &node, start, &mut diagnostics);
        }
        let mut offset = start;
        let mut children = Vec::new();
        for child in node.children() {
            let length = child.text_len();
            if let GreenElement::Node(child) = child {
                children.push((child, offset));
            }
            offset += length;
        }
        // Reverse push keeps source order on the stack (deterministic even
        // though `finalize` sorts by range anyway).
        for entry in children.into_iter().rev() {
            stack.push(entry);
        }
    }
    diagnostics
}

fn check_body(
    source: &str,
    node: &GreenNode,
    start: TextPosition,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let members = body_members(node, start);
    // Group by name, preserving first-declaration order.
    let mut groups: Vec<Vec<Member>> = Vec::new();
    let mut index_of: HashMap<String, usize> = HashMap::new();
    for member in members {
        match index_of.get(&member.name) {
            Some(&index) => groups[index].push(member),
            None => {
                index_of.insert(member.name.clone(), groups.len());
                groups.push(vec![member]);
            }
        }
    }
    for group in groups {
        if group.len() < 2 {
            continue;
        }
        // Probe conclusion 1: a group whose first member is not a property
        // signature is either silent (overloads, accessor pair) or reports a
        // shape this module does not model; it is left untouched so no
        // fabricated 2300/2717 can appear.
        if group[0].role != MemberRole::Property {
            continue;
        }
        for member in &group {
            diagnostics.push(Diagnostic::new(
                DiagnosticCode::DeclarationDuplicateTypeMember,
                Severity::Error,
                member.name_range,
                format!("Duplicate identifier '{}'.", member.name),
            ));
        }
        // Probe conclusion 2/3: 2717 only when the *rendered* type is provably
        // the written keyword type, so a text comparison is a type comparison.
        let Some(first_type) = keyword_type(source, &group[0]) else {
            continue;
        };
        for member in &group[1..] {
            if member.role != MemberRole::Property {
                continue;
            }
            let Some(here) = keyword_type(source, member) else {
                continue;
            };
            if here == first_type {
                continue;
            }
            diagnostics.push(Diagnostic::new(
                DiagnosticCode::TypeSubsequentPropertyMismatch,
                Severity::Error,
                member.name_range,
                format!(
                    "Subsequent property declarations must have the same type.  \
                     Property '{}' must be of type '{first_type}', but here has type '{here}'.",
                    member.name_text
                ),
            ));
        }
    }
}

/// The member's written type when the reference would render it verbatim:
/// a non-optional annotation whose text is a [`PRIMITIVE_TYPE_NAMES`] keyword
/// with any number of `[]` suffixes (`number[]`), and nothing else — a
/// non-canonical spelling such as `number []` or `Array<number>` renders
/// differently and is rejected by the keyword test itself.
fn keyword_type<'a>(source: &'a str, member: &Member) -> Option<&'a str> {
    if member.optional {
        return None;
    }
    let range = member.type_range?;
    let text = &source[range.start().into()..range.end().into()];
    PRIMITIVE_TYPE_NAMES
        .contains(&text.trim_end_matches("[]"))
        .then_some(text)
}
