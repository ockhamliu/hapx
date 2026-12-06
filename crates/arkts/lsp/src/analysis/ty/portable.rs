//! Portable, interner-independent representation of interned types.
//!
//! A `TyId` names a type only inside the [`TyInterner`] that produced it, so a
//! value that must outlive one interner stores this instead: a [`TyTable`], the
//! **canonical shape** of every reachable type, ordered so a node's children
//! precede it, plus one root index per exported id. Importing a table into
//! another interner re-materializes the types there.
//!
//! **Identity.** Every stored shape is constructor output, i.e. canonical.
//! `TyKey::of` (in [`super::interner`]) is the inverse of that canonicalization
//! and `TyInterner::import_canonical` interns through it, so shape ↔ id stays a
//! bijection inside one interner. A table encodes shapes (never ids) and
//! canonical order depends on the shape alone — union/intersection member
//! order is the structural preorder, properties sort by name, tuple and
//! parameter order is significant — so importing and re-exporting reproduces
//! the table node for node. That equality is what a cached answer relies on,
//! and `portable_round_trip_is_identity_in_a_fresh_interner` pins it.

use std::collections::HashMap;

use super::{
    FnParam, ObjectProp, TupleField, TyData, TyId, TyInterner, TypeParameter, TypeReference,
};

/// One canonical type shape with table-indexed children.
///
/// The variants mirror [`TyData`]; the difference is that every child is a
/// `u32` index into the same [`TyTable`] rather than a [`TyId`].
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum TyNode {
    Error,
    Unknown,
    Never,
    Void,
    Null,
    Undefined,
    Boolean,
    Number,
    String,
    BigInt,
    Symbol,
    Object,
    BoolLiteral(bool),
    /// Stored as the value's IEEE-754 bits. The interner rejects non-finite
    /// literals and normalizes `-0.0` to `0.0`, so a table holds only
    /// canonical, finite values.
    NumberLiteral(u64),
    StringLiteral(Box<str>),
    BigIntLiteral(Box<str>),
    Union(Vec<u32>),
    Intersection(Vec<u32>),
    Array(u32),
    Tuple(Vec<(u32, bool)>),
    Function(Vec<(u32, bool, bool)>, u32),
    ObjectLiteral(
        Vec<(Box<str>, u32, bool)>,
        Vec<(Box<str>, u32, u32, bool)>,
        bool,
        bool,
    ),
    Reference(Box<str>, Vec<u32>),
    TypeParameter(Box<str>, Option<u32>),
}

impl TyNode {
    /// Rebuild the interned shape, resolving child indices through `ids`.
    ///
    /// Children must already have been imported (the table is post-ordered),
    /// so every index is in range; an out-of-range index is a corrupt table
    /// and panics here rather than producing a type built from a wrong child.
    fn data(&self, ids: &[TyId]) -> TyData {
        let child = |index: u32| -> TyId {
            ids.get(index as usize)
                .copied()
                .expect("a TyTable's children precede it")
        };
        match self {
            TyNode::Error => TyData::Error,
            TyNode::Unknown => TyData::Unknown,
            TyNode::Never => TyData::Never,
            TyNode::Void => TyData::Void,
            TyNode::Null => TyData::Null,
            TyNode::Undefined => TyData::Undefined,
            TyNode::Boolean => TyData::Boolean,
            TyNode::Number => TyData::Number,
            TyNode::String => TyData::String,
            TyNode::BigInt => TyData::BigInt,
            TyNode::Symbol => TyData::Symbol,
            TyNode::Object => TyData::Object,
            TyNode::BoolLiteral(value) => TyData::BoolLiteral(*value),
            TyNode::NumberLiteral(bits) => TyData::NumberLiteral(f64::from_bits(*bits)),
            TyNode::StringLiteral(value) => TyData::StringLiteral(value.clone()),
            TyNode::BigIntLiteral(value) => TyData::BigIntLiteral(value.clone()),
            TyNode::Union(members) => TyData::Union(members.iter().map(|&m| child(m)).collect()),
            TyNode::Intersection(members) => {
                TyData::Intersection(members.iter().map(|&m| child(m)).collect())
            }
            TyNode::Array(element) => TyData::Array(child(*element)),
            TyNode::Tuple(fields) => TyData::Tuple(
                fields
                    .iter()
                    .map(|&(ty, optional)| TupleField {
                        ty: child(ty),
                        optional,
                    })
                    .collect(),
            ),
            TyNode::Function(params, returns) => TyData::Function(super::FunctionSig {
                params: params
                    .iter()
                    .map(|&(ty, optional, rest)| FnParam {
                        ty: child(ty),
                        optional,
                        rest,
                    })
                    .collect(),
                ret: child(*returns),
            }),
            TyNode::ObjectLiteral(properties, index, open, renderable) => TyData::ObjectLiteral(
                properties
                    .iter()
                    .map(|(name, ty, optional)| ObjectProp {
                        name: name.clone(),
                        ty: child(*ty),
                        optional: *optional,
                    })
                    .collect(),
                index
                    .iter()
                    .map(|(name, key, value, readonly)| super::IndexSignature {
                        name: name.clone(),
                        key: child(*key),
                        value: child(*value),
                        readonly: *readonly,
                    })
                    .collect(),
                *open,
                *renderable,
            ),
            TyNode::Reference(path, args) => TyData::Reference(TypeReference {
                path: path.clone(),
                args: args.iter().map(|&arg| child(arg)).collect(),
            }),
            TyNode::TypeParameter(name, constraint) => TyData::TypeParameter(TypeParameter {
                name: name.clone(),
                constraint: constraint.map(child),
            }),
        }
    }

    /// The node's children, in canonical order, alongside the child-index
    /// positions a parent writes.
    fn children(&self) -> Vec<u32> {
        match self {
            TyNode::Union(members) | TyNode::Intersection(members) => members.clone(),
            TyNode::Array(element) => vec![*element],
            TyNode::Tuple(fields) => fields.iter().map(|&(ty, _)| ty).collect(),
            TyNode::Function(params, returns) => params
                .iter()
                .map(|&(ty, _, _)| ty)
                .chain(std::iter::once(*returns))
                .collect(),
            TyNode::ObjectLiteral(properties, index, _, _) => properties
                .iter()
                .map(|p| p.1)
                .chain(index.iter().flat_map(|s| [s.1, s.2]))
                .collect(),
            TyNode::Reference(_, args) => args.clone(),
            TyNode::TypeParameter(_, constraint) => constraint.iter().copied().collect(),
            _ => Vec::new(),
        }
    }

    /// Accounted heap bytes of this node, for a byte-budgeted cache.
    fn accounted_bytes(&self) -> usize {
        let words = std::mem::size_of::<TyNode>();
        let children = self.children().len() * std::mem::size_of::<u32>();
        let text = match self {
            TyNode::StringLiteral(value) | TyNode::BigIntLiteral(value) => value.len(),
            TyNode::Reference(path, _) => path.len(),
            TyNode::TypeParameter(name, _) => name.len(),
            TyNode::ObjectLiteral(properties, index, _, _) => properties
                .iter()
                .map(|p| p.0.len())
                .chain(index.iter().map(|s| s.0.len()))
                .sum(),
            _ => 0,
        };
        words + children + text
    }
}

/// A canonical type subgraph plus the roots an answer refers to.
///
/// Built by [`export`](Self::export) from one interner and consumed by
/// [`import`](Self::import) into another; see the module documentation for the
/// identity proof.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct TyTable {
    /// Post-ordered nodes: every child index is lower than its parent's.
    nodes: Vec<TyNode>,
    /// One index per exported root, in the order the roots were given.
    roots: Vec<u32>,
}

impl TyTable {
    /// Export `roots` and everything they reach from `interner`.
    ///
    /// Duplicate roots are kept in `roots` (an answer may refer to the same
    /// type from several slots) while the node list is deduplicated by source
    /// id, so the table's size is the number of *distinct* reachable types.
    pub fn export(interner: &TyInterner, roots: &[TyId]) -> TyTable {
        enum Step {
            Enter(TyId),
            Exit(TyId),
        }
        let mut index: HashMap<TyId, u32> = HashMap::new();
        let mut nodes: Vec<TyNode> = Vec::new();
        let mut stack: Vec<Step> = roots.iter().rev().map(|&id| Step::Enter(id)).collect();
        while let Some(step) = stack.pop() {
            match step {
                Step::Enter(id) => {
                    if index.contains_key(&id) {
                        continue;
                    }
                    stack.push(Step::Exit(id));
                    let children: Vec<TyId> = interner.with_data(id, children_of);
                    for child in children.into_iter().rev() {
                        stack.push(Step::Enter(child));
                    }
                }
                Step::Exit(id) => {
                    if index.contains_key(&id) {
                        continue;
                    }
                    let node = interner.with_data(id, |data| node_of(data, &index));
                    index.insert(id, nodes.len() as u32);
                    nodes.push(node);
                }
            }
        }
        TyTable {
            roots: roots
                .iter()
                .map(|id| {
                    index
                        .get(id)
                        .copied()
                        .expect("every exported root was entered")
                })
                .collect(),
            nodes,
        }
    }

    /// Import this table into `interner`, answering one id per root in order.
    ///
    /// The ids belong to `interner`; the table itself is unchanged, so one
    /// cached table can be imported by any number of consumers.
    pub fn import(&self, interner: &TyInterner) -> Vec<TyId> {
        let mut ids: Vec<TyId> = Vec::with_capacity(self.nodes.len());
        for node in &self.nodes {
            ids.push(interner.import_canonical(node.data(&ids)));
        }
        self.roots
            .iter()
            .map(|&root| {
                ids.get(root as usize)
                    .copied()
                    .expect("a TyTable's roots are node indices")
            })
            .collect()
    }

    /// Accounted heap bytes, for a byte-budgeted cache.
    pub fn accounted_bytes(&self) -> usize {
        self.nodes
            .iter()
            .map(TyNode::accounted_bytes)
            .sum::<usize>()
            + self.roots.len() * std::mem::size_of::<u32>()
            + std::mem::size_of::<TyTable>()
    }

    /// The root indices, one per exported slot (see [`export`](Self::export)).
    pub fn roots(&self) -> &[u32] {
        &self.roots
    }

    /// Whether the table holds no type at all (an answer with no type slot).
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }
}

/// The `TyId` children of one interned shape, in canonical order.
fn children_of(data: &TyData) -> Vec<TyId> {
    match data {
        TyData::Union(members) | TyData::Intersection(members) => members.clone(),
        TyData::Array(element) => vec![*element],
        TyData::Tuple(fields) => fields.iter().map(|field| field.ty).collect(),
        TyData::Function(signature) => signature
            .params
            .iter()
            .map(|param| param.ty)
            .chain(std::iter::once(signature.ret))
            .collect(),
        TyData::ObjectLiteral(properties, index, _, _) => properties
            .iter()
            .map(|p| p.ty)
            .chain(index.iter().flat_map(|s| [s.key, s.value]))
            .collect(),
        TyData::Reference(reference) => reference.args.clone(),
        TyData::TypeParameter(parameter) => parameter.constraint.iter().copied().collect(),
        _ => Vec::new(),
    }
}

/// Project one interned shape into a [`TyNode`], resolving children by the
/// table indices `index` has already handed out.
fn node_of(data: &TyData, index: &HashMap<TyId, u32>) -> TyNode {
    let at = |id: TyId| -> u32 {
        index
            .get(&id)
            .copied()
            .expect("a child is exported before its parent")
    };
    match data {
        TyData::Error => TyNode::Error,
        TyData::Unknown => TyNode::Unknown,
        TyData::Never => TyNode::Never,
        TyData::Void => TyNode::Void,
        TyData::Null => TyNode::Null,
        TyData::Undefined => TyNode::Undefined,
        TyData::Boolean => TyNode::Boolean,
        TyData::Number => TyNode::Number,
        TyData::String => TyNode::String,
        TyData::BigInt => TyNode::BigInt,
        TyData::Symbol => TyNode::Symbol,
        TyData::Object => TyNode::Object,
        TyData::BoolLiteral(value) => TyNode::BoolLiteral(*value),
        TyData::NumberLiteral(value) => TyNode::NumberLiteral(value.to_bits()),
        TyData::StringLiteral(value) => TyNode::StringLiteral(value.clone()),
        TyData::BigIntLiteral(value) => TyNode::BigIntLiteral(value.clone()),
        TyData::Union(members) => TyNode::Union(members.iter().map(|&m| at(m)).collect()),
        TyData::Intersection(members) => {
            TyNode::Intersection(members.iter().map(|&m| at(m)).collect())
        }
        TyData::Array(element) => TyNode::Array(at(*element)),
        TyData::Tuple(fields) => {
            TyNode::Tuple(fields.iter().map(|f| (at(f.ty), f.optional)).collect())
        }
        TyData::Function(signature) => TyNode::Function(
            signature
                .params
                .iter()
                .map(|param| (at(param.ty), param.optional, param.rest))
                .collect(),
            at(signature.ret),
        ),
        TyData::ObjectLiteral(properties, index, open, renderable) => TyNode::ObjectLiteral(
            properties
                .iter()
                .map(|property| (property.name.clone(), at(property.ty), property.optional))
                .collect(),
            index
                .iter()
                .map(|signature| {
                    (
                        signature.name.clone(),
                        at(signature.key),
                        at(signature.value),
                        signature.readonly,
                    )
                })
                .collect(),
            *open,
            *renderable,
        ),
        TyData::Reference(reference) => TyNode::Reference(
            reference.path.clone(),
            reference.args.iter().map(|&a| at(a)).collect(),
        ),
        TyData::TypeParameter(parameter) => {
            TyNode::TypeParameter(parameter.name.clone(), parameter.constraint.map(at))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every shape the interner can build, exported and imported again.
    ///
    /// The second interner is fresh: the ids it answers are its own, and the
    /// table it re-exports must be **node for node equal** to the first one —
    /// the equality proof the module documents, exercised over every variant.
    #[test]
    fn portable_round_trip_is_identity_in_a_fresh_interner() {
        let source = TyInterner::new();
        let number = source.number();
        let string = source.string();
        let nested = source.function(
            vec![
                FnParam {
                    ty: source.array(number),
                    optional: false,
                    rest: true,
                },
                FnParam {
                    ty: string,
                    optional: true,
                    rest: false,
                },
            ],
            source.union(vec![number, source.string_literal("x"), source.null()]),
        );
        let literal = source.object_literal(vec![
            ObjectProp {
                name: "b".into(),
                ty: string,
                optional: true,
            },
            ObjectProp {
                name: "a".into(),
                ty: nested,
                optional: false,
            },
        ]);
        let ty_param = source.type_parameter("T", Some(number));
        let reference = source.reference("Map", vec![string, ty_param]);
        let tuple = source.tuple(vec![
            TupleField {
                ty: number,
                optional: false,
            },
            TupleField {
                ty: reference,
                optional: true,
            },
        ]);
        let intersection = source.intersection(vec![literal, tuple]);
        let roots = vec![
            number,
            literal,
            intersection,
            tuple,
            reference,
            ty_param,
            source.error(),
            source.never(),
            source.bigint_literal("0"),
            source.bool_literal(true),
        ];

        let table = TyTable::export(&source, &roots);
        let target = TyInterner::new();
        let imported = table.import(&target);
        assert_eq!(imported.len(), roots.len());
        for (from, to) in roots.iter().zip(&imported) {
            assert_eq!(
                source.display(*from),
                target.display(*to),
                "the imported type denotes the same shape and renders identically"
            );
        }
        // Re-exporting from the target interner reproduces the table exactly:
        // canonical order depends on the shape, never on the arena.
        let again = TyTable::export(&target, &imported);
        assert_eq!(table, again);

        // Importing twice into the same interner is hash-consing: the second
        // import answers the very ids the first did.
        assert_eq!(table.import(&target), imported);
    }

    #[test]
    fn scalar_table_is_shared_not_duplicated() {
        let source = TyInterner::new();
        let number = source.number();
        let array = source.array(number);
        let table = TyTable::export(&source, &[array, number, array]);
        assert_eq!(table.roots().len(), 3, "one root per exported slot");

        let target = TyInterner::new();
        let imported = table.import(&target);
        assert_eq!(imported[0], imported[2], "the repeated root collapses");
        assert_ne!(imported[0], imported[1], "a distinct type keeps its own id");
        assert_eq!(
            target.display(imported[0]),
            "number[]",
            "the array is the exported shape"
        );
    }

    #[test]
    fn empty_table_imports_to_no_ids() {
        let source = TyInterner::new();
        let table = TyTable::export(&source, &[]);
        assert!(table.is_empty());
        let target = TyInterner::new();
        assert!(table.import(&target).is_empty());
        assert_eq!(table.accounted_bytes(), std::mem::size_of::<TyTable>());
    }
}
