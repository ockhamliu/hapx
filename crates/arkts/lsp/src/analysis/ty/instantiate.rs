//! Explicit type-argument instantiation (gap plan P4.5a).
//!
//! [`instantiate`] is the one relation between a *generic* signature and a
//! call site's explicit type arguments: it rewrites every
//! [`TyData::TypeParameter`] the callee declares into the type argument bound
//! to that parameter's declaration position, through parameter types and the
//! return type alike.
//!
//! It is deliberately a pure rewrite over already-interned types, not a
//! constraint checker and not an inference engine:
//!
//! - A type parameter the mapping does not name is left in place. That is the
//!   *sound* direction — an un-substituted parameter is a type this stage
//!   cannot name, and the diagnostics stage treats its presence as "no report
//!   provable" rather than guessing an instantiation.
//! - Substitution is by parameter *name*, which is what the declaration order
//!   in [`crate::analysis::body::TypeParamDecl`] provides. Nesting cannot
//!   shadow here: the body HIR records no type-parameter list for a function
//!   *type* annotation, so the only names in a callee's signature are the
//!   callee's own.
//! - Structural sharing is preserved: a type that contains no mapped
//!   parameter is returned unchanged (the same [`TyId`]), and a rebuilt
//!   compound goes back through the interner, so instantiation can never mint
//!   a structurally duplicate type.
//!
//! Totality: the rewrite is depth-capped **and** node-budgeted
//! (`MAX_SUBSTITUTE_NODES`, the same shape
//! [`super::MAX_ASSIGNABILITY_NODES`] applies to the relation) and never
//! panics; past either bound it answers the un-rewritten type, which
//! downstream reads as "unresolved" and suppresses rather than misreports.
//! The depth cap alone would not bound a diamond DAG, whose shared subtrees
//! are revisited once per path.
//!
//! # Borrow discipline
//!
//! Shapes are read through [`TyInterner::with_data`], which borrows the arena
//! for the closure. Interning mutates the arena, so a constructor call must
//! never happen under that borrow: [`substitute`] first extracts the shape's
//! children under the borrow ([`Shape`]), then recurses and re-interns after
//! it ends.

use std::cell::Cell;

use super::{
    FnParam, IndexSignature, ObjectProp, TupleField, TyData, TyId, TyInterner, TypeReference,
};

/// Maximum rewrite recursion depth. Deeper than any lowered annotation
/// (the body lowering caps nesting at 192), so the bound is defence in depth.
const MAX_SUBSTITUTE_DEPTH: usize = 192;

/// Maximum number of rewritten type nodes for one top-level instantiation.
///
/// The depth cap alone does not bound the work: interned types form a DAG, so
/// one subtree shared by many parents is revisited once per path and a
/// depth-only cap permits a node count exponential in the depth. This is the
/// same budget shape [`super::MAX_ASSIGNABILITY_NODES`] applies to the
/// relation; exhausting it answers the un-rewritten type, which downstream
/// reads as "unresolved" and suppresses rather than misreports.
const MAX_SUBSTITUTE_NODES: usize = 100_000;

/// Spend one node of a substitution budget; `false` once it is exhausted.
fn charge(budget: &Cell<usize>) -> bool {
    let remaining = budget.get();
    if remaining == 0 {
        return false;
    }
    budget.set(remaining - 1);
    true
}

/// Rewrite every type parameter named by `mapping` in `ty` to its bound type
/// argument. `mapping` is the callee's declared type parameters zipped with
/// the call site's explicit type arguments, in source order.
pub fn instantiate(types: &TyInterner, ty: TyId, mapping: &[(Box<str>, TyId)]) -> TyId {
    if mapping.is_empty() {
        return ty;
    }
    let budget = Cell::new(MAX_SUBSTITUTE_NODES);
    substitute(types, ty, mapping, 0, &budget)
}

/// The children a shape's rewrite needs, extracted under the arena borrow.
///
/// `Leaf` covers every shape with no children (and every shape this rewrite
/// does not descend into). The payloads are owned so the recursion can run
/// after the borrow ends.
enum Shape {
    Param(Box<str>),
    Array(TyId),
    Tuple(Vec<TupleField>),
    Union(Vec<TyId>),
    Intersection(Vec<TyId>),
    Function(Vec<FnParam>, TyId),
    /// `(properties, index signatures, open, renderable)`: openness is carried so
    /// instantiation cannot turn an open literal (spread/computed member) into a
    /// closed one, the signatures so a substituted literal keeps the spelling a
    /// message may have to print, and renderability so a substituted unprintable
    /// literal stays unprintable.
    ObjectLiteral(Vec<ObjectProp>, Vec<IndexSignature>, bool, bool),
    Reference(TypeReference),
    Leaf,
}

fn substitute(
    types: &TyInterner,
    ty: TyId,
    mapping: &[(Box<str>, TyId)],
    depth: usize,
    budget: &Cell<usize>,
) -> TyId {
    if depth > MAX_SUBSTITUTE_DEPTH || !charge(budget) {
        return ty;
    }
    let shape = types.with_data(ty, |data| match data {
        TyData::TypeParameter(parameter) => Shape::Param(parameter.name.clone()),
        TyData::Array(element) => Shape::Array(*element),
        TyData::Tuple(fields) => Shape::Tuple(fields.clone()),
        TyData::Union(members) => Shape::Union(members.clone()),
        TyData::Intersection(members) => Shape::Intersection(members.clone()),
        TyData::Function(signature) => Shape::Function(signature.params.clone(), signature.ret),
        TyData::ObjectLiteral(props, index, open, renderable) => {
            Shape::ObjectLiteral(props.clone(), index.clone(), *open, *renderable)
        }
        TyData::Reference(reference) => Shape::Reference(reference.clone()),
        TyData::Error
        | TyData::Unknown
        | TyData::Never
        | TyData::Void
        | TyData::Null
        | TyData::Undefined
        | TyData::Boolean
        | TyData::Number
        | TyData::String
        | TyData::BigInt
        | TyData::Symbol
        | TyData::Object
        | TyData::BoolLiteral(_)
        | TyData::NumberLiteral(_)
        | TyData::StringLiteral(_)
        | TyData::BigIntLiteral(_) => Shape::Leaf,
    });
    // The arena borrow has ended; interning below is safe.
    match shape {
        Shape::Param(name) => mapping
            .iter()
            .find(|(mapped, _)| mapped.as_ref() == name.as_ref())
            .map_or(ty, |(_, argument)| *argument),
        Shape::Array(element) => {
            let rewritten = substitute(types, element, mapping, depth + 1, budget);
            if rewritten == element {
                ty
            } else {
                types.array(rewritten)
            }
        }
        Shape::Tuple(fields) => {
            let mut changed = false;
            let rewritten: Vec<TupleField> = fields
                .iter()
                .map(|field| {
                    let element = substitute(types, field.ty, mapping, depth + 1, budget);
                    changed |= element != field.ty;
                    TupleField {
                        ty: element,
                        optional: field.optional,
                    }
                })
                .collect();
            if changed { types.tuple(rewritten) } else { ty }
        }
        Shape::Union(members) => {
            let (rewritten, changed) = rewrite_members(types, &members, mapping, depth, budget);
            if changed { types.union(rewritten) } else { ty }
        }
        Shape::Intersection(members) => {
            let (rewritten, changed) = rewrite_members(types, &members, mapping, depth, budget);
            if changed {
                types.intersection(rewritten)
            } else {
                ty
            }
        }
        Shape::Function(params, ret) => {
            let mut changed = false;
            let rewritten: Vec<FnParam> = params
                .iter()
                .map(|param| {
                    let parameter = substitute(types, param.ty, mapping, depth + 1, budget);
                    changed |= parameter != param.ty;
                    FnParam {
                        ty: parameter,
                        optional: param.optional,
                        rest: param.rest,
                    }
                })
                .collect();
            let rewritten_ret = substitute(types, ret, mapping, depth + 1, budget);
            changed |= rewritten_ret != ret;
            if changed {
                types.function(rewritten, rewritten_ret)
            } else {
                ty
            }
        }
        Shape::ObjectLiteral(props, index, open, renderable) => {
            let mut changed = false;
            let rewritten: Vec<ObjectProp> = props
                .iter()
                .map(|prop| {
                    let property = substitute(types, prop.ty, mapping, depth + 1, budget);
                    changed |= property != prop.ty;
                    ObjectProp {
                        name: prop.name.clone(),
                        ty: property,
                        optional: prop.optional,
                    }
                })
                .collect();
            let rewritten_index: Vec<IndexSignature> = index
                .iter()
                .map(|signature| {
                    let key = substitute(types, signature.key, mapping, depth + 1, budget);
                    let value = substitute(types, signature.value, mapping, depth + 1, budget);
                    changed |= key != signature.key || value != signature.value;
                    IndexSignature {
                        name: signature.name.clone(),
                        key,
                        value,
                        readonly: signature.readonly,
                    }
                })
                .collect();
            if changed {
                // Rebuild through the matching constructor so an open literal
                // stays open and a signature stays spelled (the properties are
                // already canonical, so the duplicate winner is moot).
                if !renderable {
                    types.type_literal_with_unprintable_members(rewritten, rewritten_index)
                } else if !rewritten_index.is_empty() {
                    types.type_literal_with_index_signatures(rewritten, rewritten_index)
                } else if open {
                    types.open_object_literal(rewritten)
                } else {
                    types.type_literal(rewritten)
                }
            } else {
                ty
            }
        }
        Shape::Reference(reference) => {
            let (args, changed) = rewrite_members(types, &reference.args, mapping, depth, budget);
            if changed {
                types.reference(&reference.path, args)
            } else {
                ty
            }
        }
        Shape::Leaf => ty,
    }
}

/// Rewrite a list of member types, reporting whether any of them changed.
fn rewrite_members(
    types: &TyInterner,
    members: &[TyId],
    mapping: &[(Box<str>, TyId)],
    depth: usize,
    budget: &Cell<usize>,
) -> (Vec<TyId>, bool) {
    let mut changed = false;
    let mut rewritten = Vec::with_capacity(members.len());
    for member in members {
        let next = substitute(types, *member, mapping, depth + 1, budget);
        changed |= next != *member;
        rewritten.push(next);
    }
    (rewritten, changed)
}
