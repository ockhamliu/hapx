//! Type bodies: the single analysis-side answer to "which declarations have a
//! member body", "is this member a property or a callable", and "which member
//! scopes does that body open" (task `R1-TYPEBODY-MEMBER-SINGLE-SOURCE`).
//!
//! Before this module the same three questions were answered by four
//! look-alike predicates (`analysis/scope.rs::opens_member_scopes`,
//! `analysis/scope.rs::has_body_kind`, and the token-level twins in
//! `features/navigation.rs`) and by two independent member enumerations
//! (`analysis/type_members.rs` over the CST, `analysis/scope.rs` over the
//! outline). Every one of them had to be edited in step with the others, and
//! nothing failed when they drifted apart.
//!
//! # The deliberate divergences
//!
//! Six differences are *intentional today* and are named behaviour here, not
//! accidental duplication. Each has a doc comment on the item that carries it
//! and a case in this module's contract test:
//!
//! 1. **Namespace inclusion** — [`has_member_body`] includes
//!    [`ItemKind::Namespace`] because a namespace body does contribute nested
//!    symbols, while [`opens_member_scopes`] excludes it: a namespace body's
//!    function bodies are not yet lexical scopes (the documented deferral in
//!    `analysis/scope.rs`). The two predicates therefore differ on exactly one
//!    kind, and the contract test pins that they differ on exactly that one.
//! 2. **Function-member merging** — [`member_role_of_item`] reports a method as
//!    [`MemberRole::Callable`], but only `analysis/scope.rs`'s
//!    `merge_member_function_identities` merges same-named *function* members
//!    into one identity (a module-scope overload group); a field beside a
//!    method stays two identities because the reference reports it as a
//!    duplicate declaration. The merge is a policy about identity, not about
//!    membership, so it stays with its consumer; the contract test pins the
//!    merge as a named behaviour.
//! 3. **Property-first coverage** — [`member_role_of_node`] classifies every
//!    member, but `analysis/type_members.rs`'s duplicate-member rules only act
//!    on a name group whose *first* member is a property signature
//!    (`type_members::COVERAGE`); a group led by a method or an accessor is
//!    deliberately left unreported so no fabricated 2300/2717 can appear. The
//!    contract test pins the silence of that shape.
//! 4. **Member-name spelling** — [`read_member`] reports the name *value*
//!    (`'q'` → `q`, the identity the reference compares) alongside the written
//!    form, while [`outline_members`] reports only what the parser recorded,
//!    quotes included (`'q'`). The outline's spelling is a bound symbol name, so
//!    unifying it is observable; registered as
//!    `R1-TYPEBODY-MEMBER-NAME-SPELLING`.
//! 5. **Signature members** — the outline records a construct signature and an
//!    index signature as ordinary named members (`new`, `key`), while
//!    [`member_role_of_node`] deliberately leaves `TypeConstructSignature`,
//!    `TypeCallSignature` and `TypeIndexSignature` unclassified: the reference
//!    reports their duplicates as TS 2374, not as 2300/2717. Neither model
//!    enumerates the call signature. Registered as
//!    `R1-TYPEBODY-MEMBER-SIGNATURE-MEMBERS`.
//! 6. **Type literals** — a type literal body is a member body in the CST and
//!    nothing at all in the outline (`ItemKind::TypeAlias` items have no
//!    members), which is why the duplicate-member rules run on the CST.
//!
//! What is *not* a divergence: on an interface body — the one body both sides
//! model — the two enumerations must agree member for member, in source order,
//! on the shapes [`tests::AGREEMENT_CORPUS`] lists, and the contract test
//! asserts exactly that (a dropped member, an extra one, a wrong role or a
//! reordered pair reddens it).
//!
//! Nor is the member-head lookahead re-derived here: [`read_member`] projects
//! [`crate::syntax::typed_ast::declarations::MemberHead`], which reads the
//! parser's own `starts_member_head`/`is_member_modifier` tables (,
//! and owns the token-level head. This module keeps the POD `Member` and
//! the diagnostic policy above it.

use crate::syntax::SyntaxKind;
use crate::syntax::ast::{Item, ItemKind};
use crate::syntax::green::{GreenElement, GreenNode};
use crate::syntax::tree::children_with_ranges;
use crate::syntax::typed_ast::declarations::{
    MemberBody, MemberHead, MemberRole as ViewMemberRole, NodeRef, member_role_of_kind,
};
use crate::text::{TextPosition, TextRange};

/// Whether `kind`'s brace body holds members — the outline's member-body test.
///
/// Includes [`ItemKind::Namespace`]: a namespace body's declarations are
/// nested symbols of the namespace. Whether its members also open *lexical
/// scopes* is a separate question — see [`opens_member_scopes`].
pub fn has_member_body(kind: &ItemKind) -> bool {
    matches!(
        kind,
        ItemKind::Struct
            | ItemKind::Class
            | ItemKind::Interface
            | ItemKind::Annotation
            | ItemKind::Enum
            | ItemKind::Namespace
    )
}

/// Whether `kind`'s members open lexical scopes for their bodies.
///
/// The member-body kinds except [`ItemKind::Namespace`]: namespace bodies keep
/// their documented deferral (they stay a declaration container whose function
/// bodies are not yet lexical scopes), so a nested type declaration inside a
/// body hangs its method scopes off the containing scope rather than off the
/// namespace. The difference from [`has_member_body`] is exactly that one kind
/// and is pinned by this module's contract test.
pub fn opens_member_scopes(kind: &ItemKind) -> bool {
    has_member_body(kind) && !matches!(kind, ItemKind::Namespace)
}

/// Whether a CST node kind is a member body.
///
/// Its outline-side counterpart is [`has_member_body`], but the two are not one
/// predicate in two spellings: they answer in different type domains and their
/// sets differ on purpose. [`has_member_body`] names the outline kinds whose
/// bodies contain members (class, struct, interface, annotation, enum,
/// namespace — `analysis/scope.rs` reads it to bind their member
/// declarations); this predicate names the CST bodies the analysis member
/// rules walk (`analysis/type_members.rs`'s duplicate-member rules and this
/// module's reader): the interface declaration and the type literal
/// (`type T = { … }`, an inline `{ … }` annotation), because the outline models
/// a type literal as no body at all (divergence 6 above). Neither list can be
/// derived from the other, so each keeps its own; this module's contract tests
/// pin both.
pub fn is_member_body_node(kind: SyntaxKind) -> bool {
    matches!(
        kind,
        SyntaxKind::InterfaceDeclaration | SyntaxKind::TypeLiteral
    )
}

/// What a member declaration is, for every analysis-side rule that must tell
/// members apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MemberRole {
    /// A property/field signature: one value slot per name.
    Property,
    /// A callable member: a method, or a `get`/`set` accessor. Callers that
    /// must distinguish a plain method from an accessor read the accessor
    /// keyword where it exists — [`Item::signature`]'s
    /// [`accessor`](crate::syntax::ast::FunctionSignature::accessor) on the
    /// outline side, the member head's own `get`/`set` token on the CST side —
    /// because neither a CST node kind nor [`ItemKind::Function`] carries it.
    Callable,
}

/// The role of a CST member node, or `None` when the node is not a named
/// member these rules reason about (index/call/construct signatures, a member
/// the parser could not attribute, a statement that happens to sit in a body).
pub fn member_role_of_node(kind: SyntaxKind) -> Option<MemberRole> {
    // The node-kind half of the member summary lives with the typed view; this
    // function keeps the analysis-side enum the duplicate rules read.
    match member_role_of_kind(kind)? {
        ViewMemberRole::Property => Some(MemberRole::Property),
        ViewMemberRole::Callable => Some(MemberRole::Callable),
    }
}

/// The role of an outline member, or `None` when the item is not a member
/// these rules reason about (a nested type declaration, a statement, an enum
/// member — none of them participates in the duplicate/merge rules).
pub fn member_role_of_item(kind: &ItemKind) -> Option<MemberRole> {
    match kind {
        ItemKind::Field => Some(MemberRole::Property),
        ItemKind::Function => Some(MemberRole::Callable),
        _ => None,
    }
}

impl MemberRole {
    /// A stable one-byte tag for an on-disk format (the persistent
    /// public-surface index's member rows). The exhaustive match keeps the
    /// numbering in step with the enum.
    pub const fn tag(self) -> u8 {
        match self {
            MemberRole::Property => 1,
            MemberRole::Callable => 2,
        }
    }

    /// The role a [`tag`](Self::tag) names, or `None` for a byte this schema
    /// does not define.
    pub const fn from_tag(tag: u8) -> Option<MemberRole> {
        match tag {
            1 => Some(MemberRole::Property),
            2 => Some(MemberRole::Callable),
            _ => None,
        }
    }
}

/// The member declarations of an outline body item, in source order, as
/// `(name, role)` pairs.
///
/// The outline-side enumeration the CST-side one must agree with: it keeps
/// every member [`member_role_of_item`] classifies and drops the rest, exactly
/// as the binding and duplicate rules do.
pub fn outline_members(item: &Item) -> Vec<(&str, MemberRole)> {
    item.members
        .iter()
        .filter_map(|member| {
            let role = member_role_of_item(&member.kind)?;
            Some((member.name.as_deref()?, role))
        })
        .collect()
}

/// One parsed member head: its name both as a value and as written, the name
/// span, its role, and its own type annotation when it has one.
///
/// This is the CST-side enumeration's item — the one reader behind every
/// analysis-side rule that has to look at a member's head
/// (`analysis/type_members.rs`'s duplicate-member diagnostics, and the
/// agreement sweep of this module's contract test).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    /// The property name **value**: `'q'`, `"q"` and `q` name one property,
    /// and the reference's TS 2300 message prints the value.
    pub name: String,
    /// The name **as written**: TS 2717 prints the declaration's own name
    /// text, so a string-literal name keeps its quotes (`Property ''1''` —
    /// probe batch 6).
    pub name_text: String,
    pub name_range: TextRange,
    /// [`MemberRole::Property`] for a property signature, [`MemberRole::Callable`]
    /// for a method or accessor head.
    pub role: MemberRole,
    /// The member carried a `?` marker after its name.
    pub optional: bool,
    /// Byte range of the annotation's type payload (without the `:`).
    pub type_range: Option<TextRange>,
}

/// Parse a member node, or `None` when it is not a named member this analysis
/// reasons about (index/call/construct signature, a member the parser could not
/// attribute, a name spelled with escapes).
pub fn read_member(node: &GreenNode, start: TextPosition) -> Option<Member> {
    // The head is read once, by the typed view: which leading words are
    // modifiers, where the name token is, whether a `?`/`!` follows it and
    // which annotation payload belongs to it. This projection only copies the
    // names into the POD the duplicate rules compare and report.
    member_from_head(&MemberHead::cast(NodeRef::new(node, start))?)
}

/// Project one typed member head onto the analysis POD the duplicate rules
/// compare and report.
fn member_from_head(head: &MemberHead) -> Option<Member> {
    Some(Member {
        name: head.name_value().to_string(),
        name_text: head.name_text().to_string(),
        name_range: head.name_range(),
        role: match head.role() {
            ViewMemberRole::Property => MemberRole::Property,
            ViewMemberRole::Callable => MemberRole::Callable,
        },
        optional: head.optional(),
        type_range: head.type_range(),
    })
}

/// Every member of a member body, in source order.
///
/// The CST-side enumeration: the body's direct child nodes that
/// [`read_member`] classifies, which is the sequence the outline-side
/// [`outline_members`] must agree with.
pub fn body_members(body: &GreenNode, start: TextPosition) -> Vec<Member> {
    if let Some(body) = MemberBody::cast(NodeRef::new(body, start)) {
        return body
            .members()
            .filter_map(|head| member_from_head(&head))
            .collect();
    }
    // Defensive path for a node outside the member-body contract. No production
    // caller reaches it: the duplicate-member rules gate on
    // [`is_member_body_node`] and the tests stay on member bodies. It keeps the
    // historical direct-child walk so a caller this module has not seen cannot
    // silently get a *narrower* answer than before — the typed path must not
    // change what a node it does not model answers.
    children_with_ranges(body, start)
        .into_iter()
        .filter_map(|(child, range)| match child {
            GreenElement::Node(child) => read_member(&child, range.start()),
            GreenElement::Token(_) => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::ast::Module;
    use crate::syntax::typed_ast::declarations::annotation_payload;
    use crate::syntax::{ParseConfig, parse_with_config};

    /// Every [`ItemKind`] variant, so a predicate change cannot slip past the
    /// divergence pin below by adding a kind the test never asks about.
    const ALL_ITEM_KINDS: &[ItemKind] = &[
        ItemKind::Import,
        ItemKind::Export,
        ItemKind::ExportAssignment,
        ItemKind::Function,
        ItemKind::Const,
        ItemKind::Let,
        ItemKind::Var,
        ItemKind::Class,
        ItemKind::ClassExpression,
        ItemKind::Struct,
        ItemKind::Interface,
        ItemKind::Annotation,
        ItemKind::Enum,
        ItemKind::EnumMember,
        ItemKind::Field,
        ItemKind::TypeAlias,
        ItemKind::Namespace,
        ItemKind::ArrowFunction,
        ItemKind::Call,
        ItemKind::Block,
        ItemKind::Statement,
        ItemKind::Expression,
    ];

    /// The interface-body shapes on which the CST enumeration and the outline
    /// enumeration must agree, member for member and in source order.
    const AGREEMENT_CORPUS: &[&str] = &[
        "interface Empty {}",
        "interface One { a: number; }",
        "interface Many { a: number; b: string; c(): void; }",
        "interface Mixed { readonly a: number; b?: string; c(): void; get d(): number; set d(v: number); }",
        "interface Overloads { f(): void; f(value: number): void; }",
        "interface Nested { inner: { a: number; }; }",
        "interface I { a: number; }\ninterface J { b: string; }",
        "interface WithTypeParams { m<T>(value: T): T; }",
        // A member *named* `readonly` in each of the three heads the parser's
        // lookahead distinguishes: the modifier must stay out of the name on
        // both sides.
        "interface ReadonlyName { readonly: number; readonly?: string; readonly(): void; }",
        // Every modifier word the reader skips, each followed by a member head:
        // the shared member-head table (`syntax/member_head.rs`) must keep the
        // keyword out of the name on both sides. The four words the
        // parser also peels but the reader used to read as names (`async`,
        // `accessor`, `in`, `export`) are the disagreement and are part of
        // the corpus too: the reference parses `in`/`export`/`async` as member
        // modifiers (TS 1070 on the modifier, the member named by the token
        // behind it) and reads `accessor` as an unannotated member name there,
        // so the reader must reach the following name on both sides.
        "interface Modifiers { declare a: number; static b: number; public c: number; private d: number; protected e: number; abstract f: number; override g: number; readonly h: number; }",
        "interface I { async i(): void; i(): void; }",
        "interface I { accessor j: number; j: number; }",
        "interface I { in k: number; k: number; }",
        "interface I { export m: number; m: number; }",
    ];

    /// The interface bodies [`AGREEMENT_CORPUS`] contains, so the sweep cannot
    /// go vacuous.
    const AGREEMENT_BODIES: usize = 15;

    fn parse_arkts(source: &str) -> (GreenNode, Module) {
        let parsed = parse_with_config(source, ParseConfig::arkts());
        (parsed.green, parsed.module)
    }

    /// The member-body nodes of `green` in source order, with their ranges.
    fn member_body_nodes(green: &GreenNode) -> Vec<(GreenNode, TextRange)> {
        let mut found = Vec::new();
        let mut stack: Vec<(GreenNode, TextPosition)> = vec![(green.clone(), TextPosition::new(0))];
        while let Some((node, start)) = stack.pop() {
            if is_member_body_node(node.kind()) {
                found.push((node.clone(), TextRange::new(start, start + node.text_len())));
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
            for entry in children.into_iter().rev() {
                stack.push(entry);
            }
        }
        found
    }

    /// The interface bodies of `green`, named.
    fn interface_bodies(green: &GreenNode) -> Vec<(GreenNode, TextRange, String)> {
        member_body_nodes(green)
            .into_iter()
            .filter(|(node, _)| node.kind() == SyntaxKind::InterfaceDeclaration)
            .map(|(node, range)| {
                let name = header_name(&node, range.start());
                (node, range, name)
            })
            .collect()
    }

    /// The CST-side enumeration through the production reader, as
    /// `(name, role)` pairs — the shape the outline side is compared against.
    fn cst_members(body: &GreenNode, start: TextPosition) -> Vec<(String, MemberRole)> {
        body_members(body, start)
            .into_iter()
            .map(|member| (member.name, member.role))
            .collect()
    }

    fn outline_members_of(module: &Module, name: &str) -> Vec<(String, MemberRole)> {
        outline_item(module, ItemKind::Interface, name)
            .map(|item| {
                outline_members(item)
                    .into_iter()
                    .map(|(name, role)| (name.to_string(), role))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The outline item for the declaration named `name` with kind `kind`.
    fn outline_item<'a>(module: &'a Module, kind: ItemKind, name: &str) -> Option<&'a Item> {
        module
            .items
            .iter()
            .find(|item| item.kind == kind && item.name.as_deref() == Some(name))
    }

    #[test]
    fn the_member_tags_round_trip() {
        for role in [MemberRole::Property, MemberRole::Callable] {
            assert_eq!(MemberRole::from_tag(role.tag()), Some(role));
        }
        assert_eq!(MemberRole::from_tag(0), None);
        assert_eq!(MemberRole::from_tag(3), None);
    }

    /// The name of an `interface`/`type` header: the significant token after
    /// the keyword.
    fn header_name(body: &GreenNode, start: TextPosition) -> String {
        crate::syntax::tree::significant_tokens(body, start)[1]
            .0
            .text()
            .to_string()
    }

    #[test]
    fn the_two_member_body_predicates_differ_on_exactly_the_namespace() {
        let mut differing = Vec::new();
        for kind in ALL_ITEM_KINDS {
            let body = has_member_body(kind);
            let scopes = opens_member_scopes(kind);
            assert!(
                !scopes || body,
                "{kind:?}: opening member scopes implies a member body"
            );
            if body != scopes {
                differing.push(*kind);
            }
        }
        assert_eq!(
            differing,
            vec![ItemKind::Namespace],
            "namespace inclusion is the only intended divergence"
        );
        // The divergence as named behaviour, not just as a count.
        assert!(has_member_body(&ItemKind::Namespace));
        assert!(!opens_member_scopes(&ItemKind::Namespace));
        assert_eq!(
            ALL_ITEM_KINDS
                .iter()
                .filter(|kind| has_member_body(kind))
                .count(),
            6,
            "six kinds carry a member body"
        );
        assert_eq!(
            ALL_ITEM_KINDS
                .iter()
                .filter(|kind| opens_member_scopes(kind))
                .count(),
            5,
            "five of them open member scopes"
        );
        // And the CST has no member body for either of them: a namespace is a
        // member body only in the outline, a class body in neither model's
        // type-body sense.
        let (green, _) = parse_arkts("namespace N { export function f() {} }\nclass C { m() {} }");
        assert!(
            member_body_nodes(&green).is_empty(),
            "neither a namespace nor a class body is a type body"
        );
    }

    #[test]
    fn the_cst_member_body_predicate_covers_the_outline_one() {
        // An interface body is a member body in both models; a type literal is
        // a member body only in the CST (see the type-literal divergence test).
        assert!(is_member_body_node(SyntaxKind::InterfaceDeclaration));
        assert!(is_member_body_node(SyntaxKind::TypeLiteral));
        for kind in [
            SyntaxKind::ClassDeclaration,
            SyntaxKind::StructDeclaration,
            SyntaxKind::EnumDeclaration,
            SyntaxKind::NamespaceDeclaration,
            SyntaxKind::FunctionDeclaration,
            SyntaxKind::SourceFile,
        ] {
            assert!(!is_member_body_node(kind), "{kind:?}: not a type body");
        }
    }

    #[test]
    fn member_roles_classify_the_same_shapes_on_both_sides() {
        // The role maps are the shared classification: a property on the CST
        // side is a `Field` on the outline side, a callable is a `Function`.
        assert_eq!(
            member_role_of_node(SyntaxKind::FieldDeclaration),
            Some(MemberRole::Property)
        );
        assert_eq!(
            member_role_of_node(SyntaxKind::TypePropertySignature),
            Some(MemberRole::Property)
        );
        assert_eq!(
            member_role_of_item(&ItemKind::Field),
            Some(MemberRole::Property)
        );
        for kind in [
            SyntaxKind::FunctionDeclaration,
            SyntaxKind::TypeMethodSignature,
            SyntaxKind::TypeAccessorSignature,
        ] {
            assert_eq!(
                member_role_of_node(kind),
                Some(MemberRole::Callable),
                "{kind:?}"
            );
        }
        assert_eq!(
            member_role_of_item(&ItemKind::Function),
            Some(MemberRole::Callable)
        );
        // Non-members stay unclassified on both sides.
        for kind in [
            SyntaxKind::TypeIndexSignature,
            SyntaxKind::TypeCallSignature,
            SyntaxKind::TypeConstructSignature,
            SyntaxKind::BlockStatement,
        ] {
            assert_eq!(member_role_of_node(kind), None, "{kind:?}");
        }
        for kind in [
            ItemKind::Class,
            ItemKind::EnumMember,
            ItemKind::Block,
            ItemKind::Statement,
        ] {
            assert_eq!(member_role_of_item(&kind), None, "{kind:?}");
        }
    }

    #[test]
    fn the_cst_and_outline_member_enumerations_agree_on_the_shared_shapes() {
        let mut swept = 0usize;
        for source in AGREEMENT_CORPUS {
            let (green, module) = parse_arkts(source);
            for (body, range, name) in interface_bodies(&green) {
                let cst = cst_members(&body, range.start());
                let outline = outline_members_of(&module, &name);
                assert_eq!(
                    cst, outline,
                    "{name}: the CST and outline member enumerations disagree"
                );
                swept += 1;
            }
        }
        assert_eq!(
            swept, AGREEMENT_BODIES,
            "the sweep must visit every interface body in the corpus"
        );
    }

    #[test]
    fn a_peeled_member_modifier_is_not_the_member_name() {
        // Success: every word the parser peels as a member
        // modifier is skipped while a member head follows, so the CST
        // enumeration keeps the member's own name — and the outline agrees.
        // The reference reads `in`/`export`/`async` the same way (TS 1070 on
        // the modifier, the member named by the token behind it) and reads
        // `accessor` as an unannotated member name in a type body.
        for (source, name, role) in [
            (
                "interface I { async i(): void; }",
                "i",
                MemberRole::Callable,
            ),
            (
                "interface I { accessor j: number; }",
                "j",
                MemberRole::Property,
            ),
            ("interface I { in k: number; }", "k", MemberRole::Property),
            (
                "interface I { export m: number; }",
                "m",
                MemberRole::Property,
            ),
        ] {
            let (green, module) = parse_arkts(source);
            let (body, range, _) = interface_bodies(&green)
                .into_iter()
                .next()
                .expect("interface body");
            assert_eq!(
                cst_members(&body, range.start()),
                vec![(name.to_string(), role)],
                "{source}: the modifier must not become the member name"
            );
            assert_eq!(
                outline_members_of(&module, "I"),
                vec![(name.to_string(), role)],
                "{source}: the outline records the same name"
            );
        }
    }

    #[test]
    fn a_member_named_after_a_modifier_word_keeps_its_name() {
        // Boundary: a modifier word is a modifier only while a
        // member head follows. Before `:`, `?` or `(` it is the member's own
        // name, on both sides — `async: number`, `accessor()`, `in: T` and
        // `export: T` are one named member each with no pseudo modifier.
        let source = "interface I { async: number; accessor(): void; in: T; export: T; }";
        let (green, module) = parse_arkts(source);
        let (body, range, _) = interface_bodies(&green)
            .into_iter()
            .next()
            .expect("interface body");
        let expected = vec![
            ("async".to_string(), MemberRole::Property),
            ("accessor".to_string(), MemberRole::Callable),
            ("in".to_string(), MemberRole::Property),
            ("export".to_string(), MemberRole::Property),
        ];
        assert_eq!(cst_members(&body, range.start()), expected, "{source}");
        assert_eq!(outline_members_of(&module, "I"), expected, "{source}");
        // The keyword is the whole member head, not a modifier beside a name:
        // the three annotated members own their annotation, the callable one
        // owns no annotation at all.
        let members = body_members(&body, range.start());
        assert_eq!(
            members
                .iter()
                .map(|member| member.type_range.is_some())
                .collect::<Vec<_>>(),
            [true, false, true, true],
            "{source}: no annotation is attached to the wrong member"
        );
    }

    #[test]
    fn a_quoted_member_name_keeps_its_quotes_only_in_the_outline() {
        // Named divergence 4: the CST reader reports the member's name *value*
        // (`q`, the identity the reference compares), the outline records the
        // name *as written* (`'q'`). Both sides classify it as a property, and
        // unifying the spelling would rename an outline symbol, which is
        // observable — so the difference is pinned, not merged (follow-up
        // `R1-TYPEBODY-MEMBER-NAME-SPELLING`).
        let source = "interface Quoted { 'q': number; 1: string; }";
        let (green, module) = parse_arkts(source);
        let (body, range, name) = interface_bodies(&green)
            .into_iter()
            .next()
            .expect("interface body");
        assert_eq!(name, "Quoted");
        assert_eq!(
            cst_members(&body, range.start()),
            vec![
                ("q".to_string(), MemberRole::Property),
                ("1".to_string(), MemberRole::Property),
            ]
        );
        assert_eq!(
            outline_members_of(&module, "Quoted"),
            vec![
                ("'q'".to_string(), MemberRole::Property),
                ("1".to_string(), MemberRole::Property),
            ]
        );
        // The written form is kept on the CST side too, so a consumer that
        // needs the reference's spelling does not have to re-read the token.
        let members = body_members(&body, range.start());
        assert_eq!(members[0].name_text, "'q'");
        assert_eq!(members[0].name, "q");
    }

    /// The `readonly` contexts a type literal appears in, each holding one
    /// `readonly`-led member: the `type` alias body, a variable annotation, a
    /// parameter annotation, a return annotation, an `as` type, a tuple
    /// element and a generic argument.
    const READONLY_MODIFIER_BODIES: &[&str] = &[
        "type Alias = { readonly id: number };",
        "const annotated: { readonly id: number } = { id: 1 };",
        "function take(input: { readonly id: number }) {}",
        "function give(): { readonly id: number } { return { id: 1 }; }",
        "const asserted = { id: 1 } as { readonly id: number };",
        "const tuple: [{ readonly id: number }] = [{ id: 1 }];",
        "const generic: Array<{ readonly id: number }> = [];",
        "interface Body { readonly id: number; }",
    ];

    /// The three heads a member genuinely *named* `readonly` can take; the
    /// parser keeps the keyword a name before `:`, `?` and `(`.
    const READONLY_NAMED_HEADS: &[(&str, MemberRole, bool)] = &[
        ("{ readonly: number }", MemberRole::Property, false),
        ("{ readonly?: number }", MemberRole::Property, true),
        ("{ readonly(): void }", MemberRole::Callable, false),
    ];

    #[test]
    fn a_leading_readonly_is_a_modifier_in_every_member_body_context() {
        for source in READONLY_MODIFIER_BODIES {
            let (green, _module) = parse_arkts(source);
            let bodies = member_body_nodes(&green);
            assert!(!bodies.is_empty(), "{source}: no member body");
            for (body, range) in bodies {
                assert_eq!(
                    cst_members(&body, range.start()),
                    vec![("id".to_string(), MemberRole::Property)],
                    "{source}: the modifier must not become the member name"
                );
            }
        }
    }

    #[test]
    fn a_member_named_readonly_keeps_its_name_in_every_member_body_context() {
        for (head, role, optional) in READONLY_NAMED_HEADS {
            let members_of = head.trim_matches(['{', '}', ' ']);
            let sources = [
                format!("type Alias = {head};"),
                format!("const annotated: {head} = null!;"),
                format!("function take(input: {head}) {{}}"),
                format!("function give(): {head} {{ return null!; }}"),
                format!("const asserted = null! as {head};"),
                format!("const tuple: [{head}] = [null!];"),
                format!("const generic: Array<{head}> = [];"),
                format!("interface Body {{ {members_of}; }}"),
            ];
            for source in sources {
                let (green, _module) = parse_arkts(&source);
                let bodies = member_body_nodes(&green);
                assert!(!bodies.is_empty(), "{source}: no member body");
                for (body, range) in bodies {
                    let members = body_members(&body, range.start());
                    assert_eq!(members.len(), 1, "{source}: {members:?}");
                    assert_eq!(members[0].name, "readonly", "{source}");
                    assert_eq!(members[0].role, *role, "{source}");
                    assert_eq!(members[0].optional, *optional, "{source}");
                }
            }
        }
    }

    #[test]
    fn a_signature_member_is_an_outline_member_but_not_a_cst_member() {
        // Named divergence 5: the outline records a construct signature and an
        // index signature as ordinary named members (`new`, `key`), the CST
        // reader excludes both (`member_role_of_node`), and neither model
        // enumerates the call signature `(): void`. Excluding them is what the
        // duplicate rules need — the reference reports their duplicates as
        // 2374, not 2300 — while the outline's members are bound symbols, so
        // the two cannot be merged without changing what the binder sees
        // (follow-up `R1-TYPEBODY-MEMBER-SIGNATURE-MEMBERS`).
        let source = "interface WithSignatures { new (): WithSignatures; (): void; [key: string]: number; a: number; }";
        let (green, module) = parse_arkts(source);
        let (body, range, name) = interface_bodies(&green)
            .into_iter()
            .next()
            .expect("interface body");
        assert_eq!(
            cst_members(&body, range.start()),
            vec![("a".to_string(), MemberRole::Property)],
            "only the property signature is a member for the CST-side rules"
        );
        assert_eq!(
            outline_members_of(&module, &name),
            vec![
                ("new".to_string(), MemberRole::Callable),
                ("key".to_string(), MemberRole::Property),
                ("a".to_string(), MemberRole::Property),
            ]
        );
        // Every excluded CST member is a node the classification deliberately
        // leaves unclassified.
        for kind in [
            SyntaxKind::TypeConstructSignature,
            SyntaxKind::TypeCallSignature,
            SyntaxKind::TypeIndexSignature,
        ] {
            assert_eq!(member_role_of_node(kind), None, "{kind:?}");
        }
    }

    #[test]
    fn a_type_literal_body_has_no_outline_counterpart() {
        // Named divergence 6: `type Alias = { a: number }` is a member body in
        // the CST and nothing at all in the outline, which is why the
        // duplicate-member rules run on the CST.
        let source = "type Alias = { a: number; b(): void };";
        let (green, module) = parse_arkts(source);
        let bodies = member_body_nodes(&green);
        assert_eq!(bodies.len(), 1);
        assert_eq!(bodies[0].0.kind(), SyntaxKind::TypeLiteral);
        assert_eq!(
            cst_members(&bodies[0].0, bodies[0].1.start()),
            vec![
                ("a".to_string(), MemberRole::Property),
                ("b".to_string(), MemberRole::Callable),
            ]
        );
        let alias = outline_item(&module, ItemKind::TypeAlias, "Alias").expect("the alias item");
        assert!(
            alias.members.is_empty(),
            "the outline records no members for a type alias"
        );
    }

    #[test]
    fn only_function_members_merge_their_identities() {
        // Named divergence 2, pinned at the classification the merge policy
        // consumes: a same-named function pair is one identity (an overload
        // group), a same-named field pair is two, and the role this module
        // supplies says nothing about merging.
        let source = "class C { f() {}\n f() {}\n a: number = 1;\n a: string = ''; }";
        let (green, module) = parse_arkts(source);
        let class = outline_item(&module, ItemKind::Class, "C").expect("class item");
        let roles = outline_members(class);
        assert_eq!(
            roles
                .iter()
                .filter(|(name, _)| *name == "f")
                .map(|(_, role)| *role)
                .collect::<Vec<_>>(),
            [MemberRole::Callable, MemberRole::Callable]
        );
        assert_eq!(
            roles
                .iter()
                .filter(|(name, _)| *name == "a")
                .map(|(_, role)| *role)
                .collect::<Vec<_>>(),
            [MemberRole::Property, MemberRole::Property]
        );
        // The merge policy's member kind is `SymbolKind::Function`, i.e.
        // exactly the `Callable` role whose declaration is not an accessor.
        assert_eq!(
            member_role_of_item(&ItemKind::Function),
            Some(MemberRole::Callable)
        );
        assert!(
            member_body_nodes(&green).is_empty(),
            "a class body is not a type body"
        );
    }

    #[test]
    fn the_property_first_requirement_of_the_duplicate_rules_is_named() {
        // Named divergence 3: the duplicate-member rules only act when the
        // first member of a name group is a property, so a group led by a
        // method or an accessor stays silent. The classification itself is
        // total — it reports the role of both members.
        let source = "interface I { f(): void; f(): void; get g(): number; get g(): number; }";
        let (green, _) = parse_arkts(source);
        let (body, range, _) = interface_bodies(&green)
            .into_iter()
            .next()
            .expect("interface body");
        assert_eq!(
            cst_members(&body, range.start()),
            vec![
                ("f".to_string(), MemberRole::Callable),
                ("f".to_string(), MemberRole::Callable),
                ("g".to_string(), MemberRole::Callable),
                ("g".to_string(), MemberRole::Callable),
            ],
            "every member is classified, including the ones the rules leave silent"
        );
    }

    #[test]
    fn the_cst_reader_keeps_modifiers_out_of_names_and_reports_both_name_forms() {
        let source = "interface I { readonly a: number; 'q': string; 1: boolean; }";
        let (green, _) = parse_arkts(source);
        let (body, range, _) = interface_bodies(&green)
            .into_iter()
            .next()
            .expect("interface body");
        let members = body_members(&body, range.start());
        assert_eq!(
            members
                .iter()
                .map(|member| (member.name.as_str(), member.name_text.as_str()))
                .collect::<Vec<_>>(),
            [("a", "a"), ("q", "'q'"), ("1", "1")],
            "the modifier is not part of the name; a quoted name keeps its quotes only in the written form"
        );
        // The name range is the name token itself, not the member's start.
        let name_at = source.find("a:").expect("the property name");
        assert_eq!(
            members[0].name_range,
            TextRange::new(
                TextPosition::new(u32::try_from(name_at).expect("fits")),
                TextPosition::new(u32::try_from(name_at + 1).expect("fits"))
            )
        );
    }

    #[test]
    fn the_outline_enumeration_keeps_source_order_and_reports_only_classified_members() {
        let source = "interface I { z: number; a: string; m(): void; }";
        let (_, module) = parse_arkts(source);
        let item = outline_item(&module, ItemKind::Interface, "I").expect("interface item");
        assert_eq!(
            outline_members(item),
            vec![
                ("z", MemberRole::Property),
                ("a", MemberRole::Property),
                ("m", MemberRole::Callable),
            ],
            "source order, not declaration order"
        );
        // A nested type declaration is not a member of the duplicate/merge
        // rules, and a nameless item is dropped rather than reported empty.
        let parsed = parse_with_config(
            "interface I { a: number; inner: { b: number; }; }",
            ParseConfig::arkts(),
        );
        let item = outline_item(&parsed.module, ItemKind::Interface, "I").expect("interface item");
        assert!(
            outline_members(item)
                .iter()
                .all(|(name, role)| !name.is_empty() && *role == MemberRole::Property)
        );
    }

    /// Every node of `green` with its absolute range, in source order.
    fn all_nodes_with_ranges(green: &GreenNode) -> Vec<(GreenNode, TextRange)> {
        let mut found = Vec::new();
        let mut stack: Vec<(GreenNode, TextPosition)> = vec![(green.clone(), TextPosition::new(0))];
        while let Some((node, start)) = stack.pop() {
            found.push((node.clone(), TextRange::new(start, start + node.text_len())));
            let mut offset = start;
            let mut children = Vec::new();
            for child in node.children() {
                let length = child.text_len();
                if let GreenElement::Node(child) = child {
                    children.push((child, offset));
                }
                offset += length;
            }
            for entry in children.into_iter().rev() {
                stack.push(entry);
            }
        }
        found.sort_by_key(|(_, range)| (range.start(), range.end()));
        found
    }

    /// The direct-child member walk `body_members` used before batch F, kept as
    /// the oracle the typed member-body view is measured against.
    fn legacy_body_members(body: &GreenNode, start: TextPosition) -> Vec<Member> {
        children_with_ranges(body, start)
            .into_iter()
            .filter_map(|(child, range)| match child {
                GreenElement::Node(child) => read_member(&child, range.start()),
                GreenElement::Token(_) => None,
            })
            .collect()
    }

    /// The two-step CST read `annotation_type_node` used before batch F: the
    /// member's first `TypeAnnotation` child, then that node's first node child.
    fn legacy_annotation_type_node(member: &GreenNode) -> Option<GreenNode> {
        let annotation = member.children().iter().find_map(|child| match child {
            GreenElement::Node(node) if node.kind() == SyntaxKind::TypeAnnotation => Some(node),
            _ => None,
        })?;
        annotation.children().iter().find_map(|child| match child {
            GreenElement::Node(node) if !node.kind().is_trivia() => Some(node),
            _ => None,
        })
    }

    fn slice(source: &str, range: TextRange) -> &str {
        &source[usize::from(range.start())..usize::from(range.end())]
    }

    /// The payload projection this module published for the body lowering until
    /// batch G moved that consumer onto `MemberHead::type_annotation`; kept here
    /// so the frozen two-step read stays measured against the view function.
    fn annotation_type_node(member: &GreenNode, start: TextPosition) -> Option<GreenNode> {
        annotation_payload(&NodeRef::new(member, start)).map(|payload| payload.syntax().clone())
    }

    /// The typed member-body view answers exactly the frozen direct-child walk
    /// for every member body, and the annotation-payload view answers the same
    /// node the old two-step read answered for every node in the file. The
    /// object-literal shape covers the **defensive path**: a node outside the
    /// member-body contract must keep the historical walk's answer, not a
    /// narrower one.
    #[test]
    fn body_members_and_annotation_payloads_match_the_legacy_walk() {
        for source in [
            "interface Empty {}",
            "interface One { a: number; }",
            "interface Many { a: number; b: string; c(): void; }",
            "interface Mixed { readonly a: number; b?: string; c(): void; get d(): number; set d(v: number); }",
            "interface Overloads { f(): void; f(value: number): void; }",
            "interface Nested { inner: { a: number; }; }",
            "interface Generic<T> extends Base<T> { value: T; m<U>(u: U): U; }",
            "interface I { [key: string]: unknown; (): void; new (): I; }",
            "interface 接口 {\r\n  名字: string;\r\n}",
            "interface Unclosed { a: number;",
            "type Alias = { a: string; m(): void };",
            "type Nested = { inner: { deep: string } };",
            "const inline: { b: number } = value;",
            "class C { x: number; m() {} }",
            "struct S { s: string; }",
        ] {
            let (green, _) = parse_arkts(source);
            let nodes = all_nodes_with_ranges(&green);
            let mut bodies = 0usize;
            for (node, range) in &nodes {
                // Every node the typed view models — the interface and type
                // literal bodies the duplicate rules read, and the class, struct
                // and class-expression bodies the view also covers — must answer
                // the frozen walk exactly.
                if MemberBody::cast(NodeRef::new(node, range.start())).is_some() {
                    bodies += 1;
                    assert_eq!(
                        body_members(node, range.start()),
                        legacy_body_members(node, range.start()),
                        "{source}: {:?} must answer the legacy walk",
                        node.kind()
                    );
                }
                for (child, child_range) in children_with_ranges(node, range.start()) {
                    let GreenElement::Node(child) = child else {
                        continue;
                    };
                    assert_eq!(
                        annotation_type_node(&child, child_range.start())
                            .map(|node| { node.text().to_string() }),
                        legacy_annotation_type_node(&child).map(|node| node.text().to_string()),
                        "{source}: annotation payload for {:?}",
                        child.kind()
                    );
                }
            }
            assert!(bodies > 0, "{source}: no member body was exercised");
        }
    }

    /// The object-literal fallback keeps the historical answer: an
    /// `ObjectExpression` is not a member body (the duplicate rules never visit
    /// it), but a caller that asks anyway still gets the direct-child walk.
    #[test]
    fn a_non_member_body_node_keeps_the_historical_walk() {
        let source = "const o = { m() {}, value: 1 };";
        let (green, _) = parse_arkts(source);
        let (object, range) = all_nodes_with_ranges(&green)
            .into_iter()
            .find(|(node, _)| node.kind() == SyntaxKind::ObjectExpression)
            .expect("an object literal");
        // The fallback is the path that answered: an object literal is not a
        // member body, so the view must refuse it (a view that quietly accepted
        // it would take the typed path here and the equality below would not
        // notice).
        assert!(
            MemberBody::cast(NodeRef::new(&object, range.start())).is_none(),
            "an ObjectExpression is not a member body"
        );
        assert_eq!(
            body_members(&object, range.start()),
            legacy_body_members(&object, range.start())
        );
        assert_eq!(body_members(&object, range.start()).len(), 1);
    }

    /// The annotation payload is the type node, never the annotation node, and
    /// it slices the source back to the type text.
    #[test]
    fn the_annotation_payload_is_the_type_node_not_the_annotation() {
        let source = "interface I { a: number; m(x: T): void; b; }";
        let (green, _) = parse_arkts(source);
        let heads: Vec<Member> = member_body_nodes(&green)
            .into_iter()
            .flat_map(|(body, range)| body_members(&body, range.start()))
            .collect();
        assert_eq!(heads.len(), 2, "the unannotated member is not a head");
        assert_eq!(
            slice(source, heads[0].type_range.expect("a range")),
            "number"
        );
        let nodes = all_nodes_with_ranges(&green);
        let member = |name: &str| {
            nodes
                .iter()
                .find(|(node, _)| {
                    node.kind() == SyntaxKind::FieldDeclaration && node.text().starts_with(name)
                })
                .expect("a field member")
        };
        let (field, range) = member("a");
        let payload = annotation_type_node(field, range.start()).expect("a payload");
        assert_eq!(payload.kind(), SyntaxKind::TypeReference);
        assert_eq!(payload.text(), "number");
    }
}
