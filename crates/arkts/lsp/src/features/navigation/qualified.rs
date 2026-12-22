//! The **qualified member** axis: which spellings in another file reach a
//! declaration through a qualifier rather than a lexical binding
//! (`R0-QUALIFIED-MEMBER-CROSS-FILE-USE`).
//!
//! A qualified spelling reaches a declaration through a qualifier (`import { NS }
//! from './lib'; NS.v` and the module-scope `import * as ns from './lib'; ns.pick`,
//! the alias and re-export spellings alike), so neither the declaring file's token
//! scan nor the import/export enumeration can see it. This module owns both
//! directions of that question over one reader:
//!
//! * **declaration side** — [`Navigation::qualified_member_spelling`] answers how a
//!   declaration can be spelled through a qualifier at all,
//!   [`Navigation::qualified_member_uses_in_other_files`] enumerates the tokens
//!   that do, and [`Navigation::first_unprovable_qualified_member_use`] is the
//!   fail-closed refusal for a chain that reaches the declaring module's surface
//!   without proving the member. A deeper chain is followed **transitively**
//!   through whole-module re-export hops and container member hops
//!   ([`Navigation::qualified_chain_outcome`]), so a barrel alias
//!   (`export * as ns from './lib'` + `M.ns.pick`) and a nested container chain
//!   introduced by a named import (`import { NS } from './lib'; NS.nested.v`)
//!   are enumerated rather than missed, under a deterministic hop budget (,
//! * **export-alias side** —
//!   [`Navigation::qualified_name_uses_in_other_files`] is the shared loop the
//!   occurrence scan also goes through for an exported alias reached through a
//!   whole-module target (`import * as M from './barrel'; M.ns`), so the alias
//!   reading and the container-member reading cannot disagree about what
//!   qualifies.
//!
//! Depends on: [`declaration_lookup`](super::declaration_lookup),
//! [`tokens`](super::tokens).

use super::{
    AnchorTarget, EditShape, Navigation, Occurrence, OccurrenceScope, Qualified, Role,
    UnprovableMemberUse,
    containers::{container_child, container_member, is_scope_container, scope_container},
    declaration_lookup::{declaring_name, import_binding_is_hidden},
    tokens::{
        identifier_chain_at, in_package_header, is_property_access, rendered_location,
        token_index_at, token_text,
    },
};
use crate::analysis::module_graph::LoadedModule;
use crate::analysis::symbol::Namespace;
use crate::features::resolver::{caret_identifier, symbols};
use crate::syntax::{Token, TokenKind};
use crate::text::{TextPosition, TextRange};
use std::path::PathBuf;
use std::sync::Arc;

/// The hop budget of the transitive qualified-chain walk
/// ([`Navigation::qualified_chain_outcome`]): how many module-target or
/// container-member edges one qualified chain may follow before the reader gives
/// up. The module graph is cyclic (`export * as self from './self'`), so a
/// budget keeps the walk deterministic; a chain past it answers
/// [`QualifiedChain::Unproven`] and the rename refuses, never a silent miss.
const MAX_QUALIFIED_CHAIN_HOPS: usize = 16;

/// What following a **dotted qualified chain in another file** from its head to
/// the final member proved: the transitive extension of the shared reader
/// [`Navigation::qualified_member_spelling`], consumed alike by
/// [`Navigation::qualified_member_uses_in_other_files`],
/// [`Navigation::first_unprovable_qualified_member_use`] and the caret's own
/// chain reader ([`Navigation::imported_qualified_member`]), so the enumeration,
/// the refusal and the caret cannot disagree
/// (`R0-QUALIFIED-MEMBER-CROSS-FILE-USE`).
enum QualifiedChain {
    /// The final member is the declaration at this module's name token.
    Member {
        module: Arc<LoadedModule>,
        name_range: TextRange,
    },
    /// The chain names another declaration, or nothing in a module whose export
    /// table is complete: it cannot be the member.
    Unrelated,
    /// The chain could not be proven to name the member, while a prefix of it
    /// reaches the declaring module (or the hop budget ran out first): the
    /// spelling may be the member, so the rename must refuse.
    Unproven,
}

/// The declaration a qualified chain is read **against**, or the caret's
/// target-free question. The walk is the same either way; only the reading of a
/// chain that does **not** resolve differs, and that difference is the whole of
enum ChainTarget<'a> {
    /// The declaration side's question: the chain is measured against the one
    /// declaration being renamed, so a chain that resolves to another
    /// declaration is provably `Unrelated` and a chain that merely *reaches*
    /// the declaring module without resolving is `Unproven`. Every branch that
    /// compares is anchored on `module`/`name_range`.
    Declaration {
        module: &'a Arc<LoadedModule>,
        name_range: TextRange,
    },
    /// The caret's question: which declaration does the chain name at all? A
    /// caret has no target that could turn "not resolved" into "provably
    /// another declaration", so every chain this reader **owns** — a deeper
    /// chain headed by a whole-module target — and cannot resolve is
    /// `Unproven`: the refusal the rename answers with, never the silent miss
    /// that reads as "nothing to rename here".
    Caret,
}

/// What a deeper qualified chain reads its next segment from: the two surfaces
/// a chain's head can open, and the two the walk alternates through.
///
/// * a **whole module's export table** — `M.ns.pick`, and a module-scope
///   declaration of the module a module-target head names (`M.NS.pick`), read
///   through [`ModuleGraph::resolve_export`], the one re-export rule the direct
///   shape uses;
/// * a **container's own children** — `M.NS.v` and the named-import shape
///   `NS.nested.v`, read through [`container_child`], the same ownership rule
///   the container-member enumeration spells its occurrences with.
///
/// The two are one walk, not two readers: a step from either surface answers
/// the next position, so a chain cannot resolve by a rule the enumeration does
/// not use.
///
/// [`ModuleGraph::resolve_export`]:
///     crate::analysis::module_graph::ModuleGraph::resolve_export
enum ChainPosition {
    /// A whole module: the next name is a row of its export table.
    Module(Arc<LoadedModule>),
    /// A namespace/enum container: the next name is one of its children.
    Container {
        module: Arc<LoadedModule>,
        identity: TextRange,
    },
}

impl ChainPosition {
    /// The module the chain is reading in: the whole-module target itself, or
    /// the file that declares the container the chain stepped into.
    fn module(&self) -> &Arc<LoadedModule> {
        match self {
            ChainPosition::Module(module) => module,
            ChainPosition::Container { module, .. } => module,
        }
    }
}

/// What a **caret on a qualified spelling in another file** resolves to
/// ([`Navigation::imported_qualified_member`]). The third outcome is the whole
/// of: a chain this layer cannot decide must be *said*, never answered with
/// the silence that reads as "rename nothing here".
pub(super) enum QualifiedCaret {
    /// The chain resolves to this module's name token: the caret's target.
    Member {
        path: PathBuf,
        name_range: TextRange,
    },
    /// The caret is on a qualified spelling this reader does not resolve: a
    /// single-name qualifier, a receiver chain headed by a call
    /// (`factory().pick`), a member a direct chain provably names elsewhere.
    /// The caret keeps the historical resolution: `false` is *"not this
    /// reader's question"*, not a verdict about the spelling.
    Undecided,
    /// A deeper chain this reader owns — headed by a whole-module target or by
    /// a named import of a container — whose final member it cannot resolve (an
    /// unresolved segment, an intermediate that opens no container, the hop
    /// budget). The caret has no target that could decide the chain names
    /// something else, so it refuses in words: the use-side half of the refusal
    /// the declaration side already answers.
    Unproven,
    /// The head is a type-only import binding read in a value position. The
    /// binding introduces no value, so neither it nor any member of its chain
    /// has a target here.
    HiddenValue,
}

/// Whether the declaration at `name_range` in `module` is visible in
/// `namespace`: the member's own **declaration space** decides, exactly as the
/// in-file namespace path's does, so a type-position read of a value member
/// stays unresolved instead of binding it.
fn member_accepts(module: &LoadedModule, name_range: TextRange, namespace: Namespace) -> bool {
    symbols(&module.scope).into_iter().any(|symbol| {
        (symbol.name_range == name_range || symbol.identity == name_range)
            && symbol.kind.accepts(namespace)
    })
}

impl<'a> Navigation<'a> {
    /// The member a **qualified spelling in another file** names, at the tail of
    /// a dotted chain: `import { NS } from './lib'; NS.v`, `import { NS as
    /// Alias } …; Alias.v`, `import * as NS …; NS.v` and the transitive
    /// barrel-aliased deeper chain `M.ns.pick` all name the member's own
    /// declaration (`R0-QUALIFIED-MEMBER-CROSS-FILE-USE`).
    ///
    /// The in-file [`Self::qualified_namespace`] path refuses an import binding
    /// as its head on purpose (a *nested scope's* binding is no namespace); this
    /// reader is the cross-file half. The chain is read **from its tail** through
    /// the one reader the declaration side already uses
    /// ([`Self::qualified_chain_outcome`]) — no second resolution path:
    ///
    /// * the two-name shape (`NS.v`, `M.pick`) is the shared namespace-member
    ///   reader's own shape ([`Self::resolved_namespace_member_declaration`]),
    ///   which follows a named, aliased or whole-module import of the declaring
    ///   container or module to the member's own declaration — exactly the rule
    ///   the in-file path and the scan use;
    /// * a **deeper chain** (`M.ns.pick`, `M.deep.pick`, `NS.nested.v`) is
    ///   followed segment by segment — through whole-module re-export hops and
    ///   through the children of a container a named import introduced — so the
    ///   caret's answer, the enumeration and the refusal are one question asked
    ///   once (, ).
    ///
    /// Every other token is [`QualifiedCaret::Undecided`]: a plain identifier, a
    /// chain's head or intermediate qualifier (both name the module they head, a
    /// different question), a receiver chain whose head is not a plain name
    /// (`factory().pick`), and a **direct** chain that resolves to nothing this
    /// reader owns — the direct shape has always kept the historical bare-name
    /// resolution. A **deeper** chain this reader owns but cannot resolve is
    /// [`QualifiedCaret::Unproven`] instead: the use-side half of the refusal
    /// the declaration side already answers, so the caret says "cannot prove"
    /// rather than swallowing the chain.
    pub(super) fn imported_qualified_member(
        &self,
        file: &Arc<LoadedModule>,
        offset: TextPosition,
        namespace: Namespace,
    ) -> QualifiedCaret {
        let tokens = self.tokens(file);
        let Some(index) = token_index_at(&tokens, offset) else {
            return QualifiedCaret::Undecided;
        };
        if tokens[index].kind != TokenKind::Ident || !is_property_access(&tokens, index) {
            return QualifiedCaret::Undecided;
        }
        let (head, last) = identifier_chain_at(&tokens, index);
        // Only a chain's **tail** is a qualified member. Its head names the
        // module or container the chain spells, and every intermediate qualifier
        // names the module it heads — both are a different question, answered by
        // the historical bare-name resolution.
        if last != index || head == index {
            return QualifiedCaret::Undecided;
        }
        // The head must be a plain name: `factory().M.ns.pick` is a receiver
        // chain, and resolving its head by bare name would read a module the
        // chain never quotes.
        if is_property_access(&tokens, head) {
            return QualifiedCaret::Undecided;
        }
        // A head the file binds through a **`type`-only** import binding is no
        // value qualifier at this occurrence: `ns.pick` at a value
        // position names no member of a value, so the caret refuses the whole
        // chain instead of answering a member reached through a qualifier that
        // carries none. The question is the shared occurrence-level gate
        // ([`import_binding_is_hidden`], which also keeps a shadowing local from
        // being misread as the import), and it is asked on the **caret** side
        // only: the enumeration reads the same chains to collect the tokens that
        // spell the member, and a rename must not leave one of them stale.
        let head_name = token_text(file.document.text(), tokens[head].range);
        if import_binding_is_hidden(file, head_name, tokens[head].range.start()) {
            return QualifiedCaret::HiddenValue;
        }
        match self.qualified_chain_outcome(file, &tokens, index, ChainTarget::Caret) {
            QualifiedChain::Member { module, name_range } => {
                // The member's **declaration space** decides, exactly as the
                // in-file path's does: a type-position read of a value member
                // stays unresolved instead of binding it.
                if !member_accepts(&module, name_range, namespace) {
                    return QualifiedCaret::Undecided;
                }
                QualifiedCaret::Member {
                    path: module.path.clone(),
                    name_range,
                }
            }
            QualifiedChain::Unproven => QualifiedCaret::Unproven,
            QualifiedChain::Unrelated => QualifiedCaret::Undecided,
        }
    }

    /// The **refusal** a caret on an unproven qualified chain carries: the
    /// location of the caret's own token, for the message the rename answers
    /// with. `None` for every caret this reader proves (or does not own).
    ///
    /// Asked from the **position**, not from a resolved
    /// [`Anchor`](super::model::Anchor), because the chain this refusal is about
    /// is exactly the one whose target may not resolve at all: the rename entry
    /// points have to answer the refusal before the caret's `None` turns it into
    /// a silent "nothing to rename here". The probe reads the **one** chain
    /// reader ([`Self::imported_qualified_member`]) the caret entry reads, so a
    /// caret and its refusal cannot disagree
    /// (`R0-QUALIFIED-MEMBER-CROSS-FILE-USE`).
    ///
    /// The shape it covers is the use side of the refusal the declaration side
    /// already gives ([`Self::first_unprovable_qualified_member_use`]): a deeper
    /// chain this reader owns but cannot resolve — an unresolved segment, an
    /// intermediate that opens no container (`M.NS.pick` where `NS` is a
    /// whole-module alias, `NS.helper.deep`), or the reader's hop budget. A chain
    /// the reader proves — including a container hop it can follow, `M.NS.v` and
    /// `NS.nested.v` — is anchored and needs no refusal; one it proves names
    /// something else, and the direct shape, are decisions.
    pub(crate) fn qualified_member_refusal_at(
        &self,
        uri: &str,
        position: lsp_types::Position,
    ) -> Option<UnprovableMemberUse> {
        let file = self.graph.load_uri(uri)?;
        let offset = caret_identifier(&file.document, position)?.range.start();
        let namespace = file.namespaces.namespace_at(offset);
        // The in-file namespace path decides first, exactly as the caret does: a
        // proven path is never this refusal.
        if !matches!(
            self.qualified_namespace(&file, offset, namespace),
            Qualified::No
        ) {
            return None;
        }
        if !matches!(
            self.imported_qualified_member(&file, offset, namespace),
            QualifiedCaret::Unproven
        ) {
            return None;
        }
        let tokens = self.tokens(&file);
        let index = token_index_at(&tokens, offset)?;
        Some(UnprovableMemberUse {
            location: rendered_location(&file, tokens[index].range),
        })
    }

    /// The name a **qualified spelling in another file** uses for the
    /// declaration at `name_range`, when this layer proves the declaration can
    /// be reached that way, together with the container identity the qualifier
    /// must resolve to (`None` for the module-scope shape). This is the one
    /// reader both [`Self::qualified_member_uses_in_other_files`] and
    /// [`Self::first_unprovable_qualified_member_use`] go through, so the set
    /// the scan enumerates and the set the refusal guards cannot disagree.
    ///
    /// Two shapes reach a declaration through a qualifier
    /// (`R0-QUALIFIED-MEMBER-CROSS-FILE-USE`):
    ///
    /// * a **namespace/enum member** (`NS.v`): the qualifier names the
    ///   declaring container, and the member's own spelling is the name;
    /// * a **module-scope declaration the declaring module publishes under its
    ///   own name** (`ns.pick`): the qualifier is a whole-module target, which
    ///   `import * as ns from './lib'` names directly and `export * as ns from
    ///   './lib'` re-exports. The name and identity are read from the module's
    ///   export table through
    ///   [`ModuleGraph::resolve_export`](crate::analysis::module_graph::ModuleGraph::resolve_export),
    ///   the one resolution rule both spellings share, so the same declaration
    ///   is the member either way.
    ///
    /// `None` for every other declaration: a type-body member, a local binding,
    /// and a module-scope declaration no export row publishes under its own
    /// name. A namespace/enum member answers its spelling whether or not the
    /// container is export-reachable; whether the rename needs the table for it
    /// is [`Self::container_member_reachable_from_another_file`]'s separate
    /// question, and the table gate is where that negative refuses.
    ///
    /// The name it answers is the **spelling** the other file writes; whether a
    /// chain in that file actually reaches the declaration is
    /// [`Self::qualified_chain_outcome`]'s transitive question, so a barrel that
    /// re-exports the declaring module under a namespace alias
    /// (`export * as ns from './lib'` + `M.ns.pick`) is answered here and
    /// followed there.
    fn qualified_member_spelling(
        &self,
        declaring: &Arc<LoadedModule>,
        name_range: TextRange,
    ) -> Option<(String, Option<TextRange>)> {
        if let Some((container, member)) = container_member(declaring, name_range) {
            return Some((member.name.clone(), Some(container.identity)));
        }
        // The module-scope shape: the export row proves the name publishes
        // *this* declaration rather than a same-named one, which is what keeps
        // the whole-module target's `ns.name` an occurrence of this identity.
        let name = declaring_name(declaring, name_range)?;
        matches!(
            self.graph.resolve_export(&declaring.path, &name),
            Some(resolved)
                if resolved.path == declaring.path
                    && !resolved.module_target
                    && resolved.name_range == name_range
        )
        .then_some((name, None))
    }

    /// The declaration the **dotted qualified chain ending at `member_index`**
    /// names, followed transitively through whole-module re-export hops **and
    /// container member hops**: the one way a spelling in another file resolves
    /// to a member, shared by the enumeration, the fail-closed refusal and the
    /// caret (,, ).
    ///
    /// `head.member` (`NS.v`, `M.pick`) is exactly the shape the shared
    /// namespace-member reader has always covered, so it is delegated there and
    /// keeps that one rule. A deeper chain (`M.ns.pick`, `NS.nested.v`) is
    /// followed from its head one hop per qualifier, over the **same**
    /// [`ChainPosition`] walk whichever surface the head opened:
    ///
    /// * from a whole-module target, [`ModuleGraph::resolve_export`] — the same
    ///   re-export rule the direct shape uses — turns each segment into the
    ///   module it names (`export * as ns from './lib'`, and the fallthrough
    ///   `export *` case alike) or into the namespace/enum the module declares
    ///   under that name (`export namespace NS { … }`, so `M.NS.v` steps into
    ///   the container);
    /// * from a container, whether a named import introduced it
    ///   (`import { NS } from './lib'; NS.nested.v`) or a module-target step
    ///   reached it, each segment is the child that container declares
    ///   ([`container_child`]) — the ownership rule the container-member
    ///   enumeration already spells its occurrences with, so the two cannot
    ///   disagree about which members a container has.
    ///
    /// The final member is read against whichever surface the walk reached — a
    /// module export row, or the child the container declares. A hop budget
    /// ([`MAX_QUALIFIED_CHAIN_HOPS`]) bounds the walk on a cyclic graph; a chain
    /// past it answers [`QualifiedChain::Unproven`], never a silent miss.
    ///
    /// `target` is what the chain is read **against**: the declaration being
    /// renamed ([`ChainTarget::Declaration`]) or the caret's target-free
    /// question ([`ChainTarget::Caret`]). The walk is identical; only the
    /// `Unrelated`/`Unproven` split of a chain that does not resolve differs,
    /// because the caret has no declaration a "not resolved" could be compared
    /// with.
    ///
    /// [`ModuleGraph::resolve_export`]:
    ///     crate::analysis::module_graph::ModuleGraph::resolve_export
    fn qualified_chain_outcome(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        member_index: usize,
        target: ChainTarget<'_>,
    ) -> QualifiedChain {
        let (head, last) = identifier_chain_at(tokens, member_index);
        // Only a chain's **tail** is a member a two-level-or-deeper spelling can
        // name; a head that is itself the token (`run` in `M.Box().run()`) is no
        // qualified member here.
        if last != member_index || head == member_index {
            return QualifiedChain::Unrelated;
        }
        let text = file.document.text();
        let member = token_text(text, tokens[member_index].range);
        // The two-name chain is the shared namespace-member reader's own shape.
        if head + 2 == member_index {
            return match self.resolved_namespace_member_declaration(
                file,
                tokens,
                head,
                member_index,
            ) {
                Some((module, module_tokens, declaration)) => QualifiedChain::Member {
                    name_range: module_tokens[declaration].range,
                    module,
                },
                None => match target {
                    ChainTarget::Declaration {
                        module: declaring,
                        name_range: declaring_range,
                    } => {
                        // A head that still names the declaring module's
                        // surface — a whole-module target or the declaring
                        // container — may name the member, so the rename
                        // refuses; a head that resolves elsewhere is provably a
                        // different value.
                        let container_identity = container_member(declaring, declaring_range)
                            .map(|(found, _)| found.identity);
                        let head_name = token_text(text, tokens[head].range);
                        let names_declaring = matches!(
                            self.anchor_target(file, head_name, tokens[head].range.start()),
                            Some(AnchorTarget::Imported {
                                resolved: Some(resolved),
                                ..
                            }) if resolved.path == declaring.path
                                && (resolved.module_target
                                    || container_identity.is_some_and(|identity| {
                                        resolved.name_range == identity
                                    }))
                        );
                        if names_declaring {
                            QualifiedChain::Unproven
                        } else {
                            QualifiedChain::Unrelated
                        }
                    }
                    // The caret never refuses a **direct** chain: `ns.pick` is
                    // the shape the shared reader has always answered, and an
                    // unresolved direct access keeps the historical lexical
                    // resolution (``'s refusal is the declaration side's,
                    // where the target is known).
                    ChainTarget::Caret => QualifiedChain::Unrelated,
                },
            };
        }
        // A deeper chain opens on a **whole-module target** (a module the chain
        // follows through its export table) or on a **container** a named
        // binding introduces (a namespace/enum whose children the chain reads
        // directly): the two heads that name a surface to follow. Every other
        // head opens no walk.
        let head_name = token_text(text, tokens[head].range);
        let mut current = match self.anchor_target(file, head_name, tokens[head].range.start()) {
            Some(AnchorTarget::Imported {
                resolved: Some(resolved),
                ..
            }) => {
                if resolved.module_target {
                    ChainPosition::Module(resolved.file)
                } else if let Some(identity) =
                    scope_container(&resolved.file, resolved.name_range).map(|c| c.identity)
                {
                    // A named binding of a container (`import { NS } from
                    // './lib'; NS.nested.v`) names the container's own
                    // children, exactly as the module-target step below names a
                    // module's export table.
                    ChainPosition::Container {
                        module: resolved.file,
                        identity,
                    }
                } else if matches!(
                    target,
                    ChainTarget::Declaration { module, .. } if resolved.path == module.path
                ) {
                    // A named binding of a **non-container** declaration of the
                    // declaring module is the deeper-chain half of the ``
                    // refusal (`M.helper.v`): no surface to follow, but a head
                    // that may still name the member.
                    return QualifiedChain::Unproven;
                } else {
                    return QualifiedChain::Unrelated;
                }
            }
            _ => return QualifiedChain::Unrelated,
        };
        // Whether the walk has reached the question it must decide against. The
        // caret owns every deeper chain it opens, so its unresolved steps always
        // fail closed; the declaration side only fails closed once a
        // prefix reaches the declaring module, so an unrelated same-named chain
        // stays `Unrelated`.
        let mut touched = match target {
            ChainTarget::Declaration { module, .. } => current.module().path == module.path,
            ChainTarget::Caret => true,
        };
        let mut segment = head + 2;
        let mut hops = 0usize;
        while segment < member_index {
            if hops >= MAX_QUALIFIED_CHAIN_HOPS {
                // The budget ran out with the member unproven: fail closed
                // rather than answer a set that may leave the use stale.
                return QualifiedChain::Unproven;
            }
            hops += 1;
            let name = token_text(text, tokens[segment].range);
            let step = match current {
                // A whole-module surface: `resolve_export` — the same re-export
                // rule the direct shape uses — turns the segment into the module
                // it names (`export * as ns from './lib'`, and the fallthrough
                // `export *` case alike) or into the **container** the module
                // declares under that name (`export namespace NS { … }`).
                ChainPosition::Module(module) => {
                    match self.graph.resolve_export(&module.path, name) {
                        Some(resolved) if resolved.module_target => {
                            ChainPosition::Module(resolved.file)
                        }
                        Some(resolved) => {
                            if let Some(identity) =
                                scope_container(&resolved.file, resolved.name_range)
                                    .map(|c| c.identity)
                            {
                                // An intermediate segment naming a container
                                // (`M.NS.v`): the chain steps into the container
                                // and reads its children from here on.
                                ChainPosition::Container {
                                    module: resolved.file,
                                    identity,
                                }
                            } else {
                                // A declaration that opens no container cannot be
                                // qualified further (`M.helper.v`), refused exactly
                                // as `` fixed it.
                                return if touched {
                                    QualifiedChain::Unproven
                                } else {
                                    QualifiedChain::Unrelated
                                };
                            }
                        }
                        // A segment `resolve_export` cannot follow may be absent
                        // from a complete export table *or* truncated by the
                        // resolver's own cycle guard; the two are
                        // indistinguishable here, so an unresolved deeper chain
                        // fails closed instead of guessing "absent".
                        None => return QualifiedChain::Unproven,
                    }
                }
                // A container's own children: the segment is the child the
                // container declares, read by the same ownership rule the
                // container-member enumeration uses. A child that is no
                // container cannot be qualified further, and a name the
                // container does not declare cannot be followed; a container
                // body holds declarations and no module re-export (a namespace
                // cannot reopen a module surface), so neither can reach a
                // module the walk has not already reached — the chain is
                // `Unrelated` until a prefix has touched the declaring module,
                // and `Unproven` once it has.
                ChainPosition::Container { module, identity } => {
                    let next = container_child(&module, identity, name)
                        .filter(|child| is_scope_container(child))
                        .map(|child| child.identity);
                    match next {
                        Some(identity) => ChainPosition::Container { module, identity },
                        None => {
                            return if touched {
                                QualifiedChain::Unproven
                            } else {
                                QualifiedChain::Unrelated
                            };
                        }
                    }
                }
            };
            if let ChainTarget::Declaration { module, .. } = target
                && step.module().path == module.path
            {
                touched = true;
            }
            current = step;
            segment += 2;
        }
        // The final member: a row of the module's export table from a
        // whole-module position, the child the container declares from a
        // container position — one answer, whichever surface the chain reached.
        let member_declaration = match &current {
            ChainPosition::Module(module) => self
                .graph
                .resolve_export(&module.path, member)
                .filter(|resolved| !resolved.module_target)
                .map(|resolved| (resolved.file, resolved.name_range)),
            ChainPosition::Container { module, identity } => {
                container_child(module, *identity, member)
                    .map(|child| (module.clone(), child.name_range))
            }
        };
        match member_declaration {
            Some((module, name_range)) => QualifiedChain::Member { module, name_range },
            // The chain reached the question's surface without resolving the
            // member: unprovable, so the rename refuses.
            None => {
                let reaches = match target {
                    ChainTarget::Declaration { module, .. } => {
                        touched || current.module().path == module.path
                    }
                    ChainTarget::Caret => touched,
                };
                if reaches {
                    QualifiedChain::Unproven
                } else {
                    QualifiedChain::Unrelated
                }
            }
        }
    }

    /// The use sites of a **qualified member** of another file, reached
    /// through a qualifier: a namespace/enum member
    /// (`import { NS } from './lib'; NS.v`) or a **module-scope export** the
    /// declaring module publishes under its own name through a whole-module
    /// target (`import * as ns from './lib'; ns.pick`, and the same spelling
    /// where `ns` arrives through a re-export — `export * as ns from './lib'`,
    /// however many whole-module hops deep), in all their import spellings
    /// (`R0-QUALIFIED-MEMBER-CROSS-FILE-USE`).
    ///
    /// Neither shape is a lexical binding of the importing file, so the
    /// declaring file's token scan and the import/export enumeration both miss
    /// it. The qualifier is resolved instead — the shared reader follows a
    /// named, aliased or whole-module import of the declaring container or
    /// module to the member's own declaration, transitively through every
    /// whole-module re-export hop and every container member hop the chain
    /// names (`M.ns.pick`, `M.NS.v`, `NS.nested.v`) — and only a token that
    /// resolves to the very identity being scanned is an occurrence.
    pub(super) fn qualified_member_uses_in_other_files(
        &self,
        declaring: &Arc<LoadedModule>,
        name_range: TextRange,
        scope: OccurrenceScope<'_>,
    ) -> Vec<Occurrence> {
        let Some((name, _)) = self.qualified_member_spelling(declaring, name_range) else {
            return Vec::new();
        };
        self.qualified_name_uses_in_other_files(declaring, &name, name_range, scope)
    }

    /// The tokens of the **other files** that spell `name` through a qualifier
    /// resolving to the declaration at `(declaring.path, name_range)`: the
    /// shared loop behind [`Self::qualified_member_uses_in_other_files`] and
    /// the exported-alias enumeration of
    /// [`Self::declaration_occurrences`].
    ///
    /// The name is the *reader's* parameter rather than the declaration's own:
    /// a namespace/enum member carries its spelling in the declaring scope, an
    /// **exported alias** (`export { X as ns } from './lib'`) is spelled in the
    /// exporting module's export table instead, and both are read by the same
    /// per-file reader ([`Self::qualified_member_occurrences`]), so the two
    /// cannot disagree about what qualifies.
    pub(super) fn qualified_name_uses_in_other_files(
        &self,
        declaring: &Arc<LoadedModule>,
        name: &str,
        name_range: TextRange,
        scope: OccurrenceScope<'_>,
    ) -> Vec<Occurrence> {
        let mut out = Vec::new();
        // The spelling every occurrence of this enumeration carries is `name`
        // — the reader below skips any other token — so the shared
        // member-spelling candidate index answers "which files can contribute"
        // with the same reliable-negative contract the member axis uses
        // Without it every
        // qualified member's reverse query read the text of the whole table,
        // which is the exact N-growth the candidate index removes; `None`
        // (disabled, incomplete, over budget, cancelled) keeps the historical
        // whole-table scope, never an empty answer.
        for candidate in self.member_candidate_paths_for(declaring, name, scope) {
            if candidate == declaring.path {
                continue;
            }
            let Some(text) = self.snapshot.text_for_path(&candidate) else {
                continue;
            };
            if !text.contains(name) {
                continue;
            }
            let Some(file) = self.graph.load(&candidate) else {
                continue;
            };
            out.extend(self.qualified_member_occurrences(&file, name, declaring, name_range));
        }
        out
    }

    /// The tokens of one file that spell `name` as a **qualified member**
    /// resolving to the declaration at `declaring`'s `name_range`, at any chain
    /// depth ([`Self::qualified_chain_outcome`]).
    ///
    /// The reader is parameterized by the **declaring module** and the
    /// **spelling** rather than by a path, so the qualified-member enumeration
    /// and the exported-alias enumeration stay one body: both ask the same
    /// transitive question, and only a chain that resolves to this very
    /// declaration is an occurrence.
    fn qualified_member_occurrences(
        &self,
        file: &Arc<LoadedModule>,
        name: &str,
        declaring: &Arc<LoadedModule>,
        name_range: TextRange,
    ) -> Vec<Occurrence> {
        let text = file.document.text();
        let tokens = self.tokens(file);
        let mut out = Vec::new();
        for (index, token) in tokens.iter().enumerate() {
            if token.kind != TokenKind::Ident
                || token_text(text, token.range) != name
                || in_package_header(file, token.range)
                || !is_property_access(&tokens, index)
            {
                continue;
            }
            let QualifiedChain::Member {
                module,
                name_range: found,
            } = self.qualified_chain_outcome(
                file,
                &tokens,
                index,
                ChainTarget::Declaration {
                    module: declaring,
                    name_range,
                },
            )
            else {
                continue;
            };
            if module.path != declaring.path || found != name_range {
                continue;
            }
            out.push(Occurrence {
                uri: file.uri.clone(),
                range: token.range,
                role: Role::Use,
                renamable: true,
                text: name.to_string(),
                edit: EditShape::Plain,
            });
        }
        out
    }

    /// The first same-named **qualified spelling in another file** that claims a
    /// name from the declaring module without resolving to the qualified member
    /// being renamed: the cross-file half of the shape-level refusal
    /// (`R0-QUALIFIED-MEMBER-CROSS-FILE-USE`).
    ///
    /// A spelling the shared reader resolves to the member is a covered use
    /// ([`Self::qualified_member_occurrences`]); one it resolves to another
    /// declaration is provably different. The refusal is for the third case:
    /// a chain that reaches — or may reach, past its hop budget — the declaring
    /// module's surface without proving the member (`ns.sub.pick`, `M.NS.v`),
    /// which this layer cannot decide either way, so the rename refuses rather
    /// than answer a set that may leave it stale.
    /// The qualified-member refusal over an explicit candidate list.
    ///
    /// A rename request already knows the table files that spell the names it
    /// may rewrite (its spelling scope), so the refusal runs on that lexical
    /// superset instead of building the shared candidate generation (issue
    /// `None` keeps the index's candidate scope.
    pub(super) fn first_unprovable_qualified_member_use_in(
        &self,
        declaring: &Arc<LoadedModule>,
        name_range: TextRange,
        candidates: Option<&[PathBuf]>,
    ) -> Option<UnprovableMemberUse> {
        let (name, _) = self.qualified_member_spelling(declaring, name_range)?;
        // The refusal is a predicate over the files that can spell the name.
        // The caller's lexical scope and the index both answer that set, so
        // the retained files' identity readers decide either way.
        let paths: Vec<PathBuf> = match candidates {
            Some(paths) => paths.to_vec(),
            None => self.member_candidate_paths_for(declaring, &name, OccurrenceScope::Table),
        };
        for candidate in paths {
            if candidate == declaring.path {
                continue;
            }
            let Some(text) = self.snapshot.text_for_path(&candidate) else {
                continue;
            };
            if !text.contains(name.as_str()) {
                continue;
            }
            let Some(file) = self.graph.load(&candidate) else {
                continue;
            };
            let tokens = self.tokens(&file);
            for (index, token) in tokens.iter().enumerate() {
                if token.kind != TokenKind::Ident
                    || token_text(&text, token.range) != name
                    || in_package_header(&file, token.range)
                    || !is_property_access(&tokens, index)
                {
                    continue;
                }
                match self.qualified_chain_outcome(
                    &file,
                    &tokens,
                    index,
                    ChainTarget::Declaration {
                        module: declaring,
                        name_range,
                    },
                ) {
                    QualifiedChain::Unproven => {
                        return Some(UnprovableMemberUse {
                            location: rendered_location(&file, token.range),
                        });
                    }
                    QualifiedChain::Member { .. } | QualifiedChain::Unrelated => continue,
                }
            }
        }
        None
    }
}
