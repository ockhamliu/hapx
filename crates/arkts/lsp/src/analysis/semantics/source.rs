//! The source map between declaration handles and the outline declaration
//! tree.
//!
//! The reverse direction is one rule: a declaration's **own** name token is its
//! [`DefSite`], and its position in the outline item tree is its [`DefPath`].
//! Neither is inferred from a spelling or re-lexed from source text — the
//! outline item is the declaration record, and its `name_range` is the token the
//! parser recorded for it.
//!
//! The outline item tree is the declaration tree this slice paths over: whether
//! the typed views order nested declarations identically is a proof this slice
//! does not claim, and the residual is registered as
//! `R-429-S1-DEFPATH-TYPED-VIEW` in architecture §30.
//!
//! A declaration group (an overload group, a merged `var` group) is answered
//! from the **binder's** identity: every symbol whose `identity` is the group's
//! token is a declaration of the group, and each is mapped back to its own
//! outline item by the item's exact full range. A member that cannot be mapped
//! makes the whole answer [`Absent`] — a partial group must not be published as
//! the group.

use crate::analysis::scope::Scope;
use crate::analysis::symbol::{Symbol, SymbolKind};
use crate::analysis::version::ModelVersion;
use crate::base_db::FileId;
use crate::syntax::{Item, Module};
use crate::text::{TextPosition, TextRange};

use super::Semantics;
use super::def::{
    Absent, DeclarationSet, Def, DefId, DefPath, DefSite, PARTIAL_IMPORT_BINDING,
    PARTIAL_SIGNATURE_SLOT,
};

impl Semantics<'_, '_> {
    /// The declaration whose own name token is `site`, if the declaration tree
    /// of `site.file` holds it in this generation.
    ///
    /// `None` is the fail-closed answer for a site this slice cannot path: a
    /// parameter/type-parameter slot or a named import binding (their tokens are
    /// binder facts, not outline declaration records — see
    /// [`super::PARTIAL_SIGNATURE_SLOT`] and [`super::PARTIAL_IMPORT_BINDING`]).
    pub fn def_at_name(&self, site: DefSite) -> Option<Def> {
        if site.name_range.is_empty() {
            return None;
        }
        let parsed = self.snapshot.parse_id(site.file)?;
        def_for_name_range(&parsed.output.module, site, self.version)
    }

    /// The source-map identity of `def`, or `None` when the handle belongs to a
    /// different [`ModelVersion`] (the fail-closed stale gate).
    pub fn site_of(&self, def: &Def) -> Option<DefSite> {
        match self.revalidate(def) {
            DeclarationSet::One(def) => Some(def.site()),
            DeclarationSet::Merged(_) | DeclarationSet::Absent(_) => None,
        }
    }

    /// The current generation's answer for a handle minted by a facade: the
    /// handle itself when the versions match, [`Absent::Stale`] otherwise.
    pub fn revalidate(&self, def: &Def) -> DeclarationSet {
        if def.version() == self.version() {
            DeclarationSet::One(def.clone())
        } else {
            DeclarationSet::Absent(Absent::Stale)
        }
    }
}

/// The declaration whose own name token is `site.name_range`, in `module`.
pub(crate) fn def_for_name_range(
    module: &Module,
    site: DefSite,
    version: ModelVersion,
) -> Option<Def> {
    // Pre-order visits a declaration statement before the declarator that
    // spells its name, and both records carry the same name token. The deepest
    // match is the declaration the token belongs to (the declarator, the
    // member), so later matches replace earlier ones.
    let mut found = None;
    for_each_item(&module.items, &mut |item, path| {
        if item.name_range == Some(site.name_range) {
            found = Some(Def::new(
                DefId {
                    file: site.file,
                    path: def_path(path),
                },
                site,
                item.kind,
                version,
            ));
        }
    });
    found
}

/// The declaration group `identity` names, in source order.
///
/// Each symbol of the group is mapped to its own declaration item by the item's
/// exact full range, so a merged declaration keeps its own site even though the
/// binder rewrote its `name_range` to the group identity.
pub(crate) fn defs_for_identity(
    module: &Module,
    scope: &Scope,
    file: FileId,
    identity: TextRange,
    version: ModelVersion,
) -> DeclarationSet {
    let mut symbols = Vec::new();
    collect_identity(scope, identity, &mut symbols);
    if symbols.is_empty() {
        return DeclarationSet::Absent(Absent::NoBinding);
    }
    symbols.sort_by_key(|symbol| symbol.range.start());
    let mut defs = Vec::with_capacity(symbols.len());
    for symbol in symbols {
        let Some(def) = def_for_symbol(module, file, symbol, version) else {
            return DeclarationSet::Absent(Absent::Partial(if symbol.kind == SymbolKind::Import {
                PARTIAL_IMPORT_BINDING
            } else {
                PARTIAL_SIGNATURE_SLOT
            }));
        };
        defs.push(def);
    }
    if defs.len() == 1 {
        DeclarationSet::One(defs.pop().expect("one declaration"))
    } else {
        DeclarationSet::Merged(defs.into())
    }
}

/// The declaration `symbol` names: its own outline item, matched by full range.
///
/// An import binding is the one symbol whose site is its own token while its
/// item is the clause that binds it; the clause's `name_range` is the binding
/// token only for the default form the parser records it on.
fn def_for_symbol(
    module: &Module,
    file: FileId,
    symbol: &Symbol,
    version: ModelVersion,
) -> Option<Def> {
    if symbol.kind == SymbolKind::Import {
        let site = DefSite {
            file,
            name_range: symbol.name_range,
        };
        return def_for_name_range(module, site, version);
    }
    let mut found = None;
    for_each_item(&module.items, &mut |item, path| {
        if found.is_none() && item.range == symbol.range {
            found = item
                .name_range
                .filter(|range| !range.is_empty())
                .map(|range| {
                    Def::new(
                        DefId {
                            file,
                            path: def_path(path),
                        },
                        DefSite {
                            file,
                            name_range: range,
                        },
                        item.kind,
                        version,
                    )
                });
        }
    });
    found
}

fn def_path(segments: &[u32]) -> DefPath {
    DefPath::from_segments(segments.to_vec())
}

fn collect_identity<'s>(scope: &'s Scope, identity: TextRange, out: &mut Vec<&'s Symbol>) {
    for symbol in &scope.symbols {
        if symbol.identity == identity {
            out.push(symbol);
        }
    }
    for child in &scope.child_scopes {
        collect_identity(child, identity, out);
    }
}

/// Visit every outline item with its declaration-tree path, depth-first in
/// source order.
///
/// Iterative on an explicit stack: the outline nests one item per block/control
/// statement, so a deeply nested recovered file must not cost a stack frame per
/// level. The path handed to `visit` includes the visited item's own index.
fn for_each_item(items: &[Item], visit: &mut impl FnMut(&Item, &[u32])) {
    let mut path: Vec<u32> = Vec::new();
    let mut stack: Vec<(&[Item], usize)> = vec![(items, 0)];
    while let Some(frame) = stack.last_mut() {
        if frame.1 == frame.0.len() {
            stack.pop();
            if !stack.is_empty() {
                path.pop();
            }
            continue;
        }
        let index = frame.1;
        frame.1 += 1;
        let siblings = frame.0;
        let item = &siblings[index];
        path.push(u32::try_from(index).expect("an item index fits u32"));
        visit(item, &path);
        if item.members.is_empty() {
            path.pop();
        } else {
            stack.push((&item.members, 0));
        }
    }
}

/// The name token `at` sits in, from the parse's own token stream, or `None`
/// when the position is not on an identifier token.
///
/// The descent follows only the child that contains `at`, so the cost is the
/// tree's depth rather than its token count; ranges are the parser's own, so no
/// text is re-lexed.
pub(crate) fn identifier_at(
    root: &crate::syntax::GreenNode,
    at: TextPosition,
) -> Option<(String, TextRange)> {
    let mut node = root.clone();
    let mut start = TextPosition::new(0);
    loop {
        let mut next = None;
        for (element, range) in crate::syntax::tree::children_with_ranges(&node, start) {
            if range.contains(at) {
                next = Some((element, range));
                break;
            }
        }
        let (element, range) = next?;
        match element {
            crate::syntax::GreenElement::Token(token) => {
                // A private member (`#value`) is an identifier token of its own
                // kind; every other token is punctuation, a literal or a
                // keyword, none of which names a declaration or a use.
                if !matches!(
                    token.kind(),
                    crate::syntax::SyntaxKind::Token(
                        crate::syntax::TokenKind::Ident | crate::syntax::TokenKind::PrivateIdent
                    )
                ) {
                    return None;
                }
                return Some((token.text().to_string(), range));
            }
            crate::syntax::GreenElement::Node(child) => {
                start = range.start();
                node = child;
            }
        }
    }
}
