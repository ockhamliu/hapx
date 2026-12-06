//! The qualified type-name member rule.
//!
//! A **qualified type name** reads its members off the declaration its head
//! names: `window.WindowStage` is the `WindowStage` member of the `window`
//! namespace. When a segment is not a member, the reference reports one
//! diagnostic on that segment's token:
//!
//! ```text
//! declare namespace window { export class WindowStage {} }
//! function f(stage: window.abstract): void {}
//! //                    ~~~~~~~~
//! // 2694: Namespace 'window' has no exported member 'abstract'.
//! ```
//!
//! Without this rule a qualified type-name typo was silent in every profile:
//! `analysis::infer` interns a non-builtin name as a
//! [`TyData::Reference`](crate::analysis::ty::TyData) and the relation rules
//! refuse to report against a named target.
//!
//! # The walk
//!
//! One **qualified type node** — a [`TypeRef::Name`] whose text is a dotted
//! path, or the base of a [`TypeRef::Generic`] — is read segment by segment,
//! each segment asked of the container the previous ones proved:
//!
//! * a declared, namespace-like segment (a nested `namespace`, an `enum`)
//!   becomes the container for the next segment;
//! * a segment the container provably does not declare is the diagnostic;
//! * anything the walk cannot prove stops the whole name silently. A *present*
//!   member that is not a container (`ns.SomeClass.deeper`) stops it too: the
//!   deeper segment belongs to the TS 2713/2702 family, so 2694 there would be
//!   a wrong code rather than a missing one.
//!
//! The **container** is either a **local** namespace/enum declaration, read
//! from the bound scope's symbol children ([`crate::analysis::scope`]) — the
//! same list navigation resolves a qualified read against — or the declaration
//! an **import binding** resolves to, read through
//! [`QualifiedMemberResolver`], the port the analysis layer implements over the
//! module graph.
//!
//! # Which head the rule looks for, and why the space matters
//!
//! The head is resolved in the **namespace meaning** of the occurrence, which
//! is TypeScript's own reading of a qualified name's left-hand side and is not
//! "the innermost binding of that name" (probed against DevEco 26.0.0.851 /
//! TS 4.9.5 strict, 2026-10-08):
//!
//! | source | reference | this rule |
//! |---|---|---|
//! | `declare namespace A { class B {} }` + `type T = A.C;` | 2694 on `C` | report |
//! | `enum A { B }` + `type T = A.C;` | 2694 on `C` | report |
//! | `class A { b(): void {} }` + `type T = A.b;` | 2713 | silent |
//! | `interface A { x: number }` + `type T = A.x;` | 2713 | silent |
//! | `type A = number;` + `type T = A.x;` | 2702 | silent |
//! | `declare namespace A { const x: number }` + `type T = A.x;` | 2749 | silent |
//! | `type T = nope.abstract;` | 2503 on `nope` | silent |
//! | inner `class`/`interface`/`type`/parameter named `A`, outer `namespace A` | 2694 through the **outer** namespace | report |
//! | `declare namespace A { namespace B { class C {} } }` + `type T = A.B.missing;` | 2694, `Namespace 'A.B'` | report |
//! | `declare namespace ns { class Box<T> {} }` + `type T = ns.Missing<number>;` | 2694 on `Missing` | report |
//! | `type T = ns.Box \| ns.Missing;` / `type T = ns.Missing[];` | 2694 on `Missing` | report |
//!
//! Three consequences are load-bearing:
//!
//! * a name that exists in **any** declaration space is never reported (a
//!   *value* member read in a type position is the reference's 2749);
//! * a container kind with no namespace meaning (a class, an interface, a type
//!   alias) is skipped and the search keeps walking outward, like the
//!   reference, so a shadowing local does not become a false 2694;
//! * the message names the container by the **path walked so far**
//!   (`A.B.missing` reports `Namespace 'A.B' …`).
//!
//! # Anchor, and where the written path comes from
//!
//! The reference anchors on the missing segment itself. The lowered
//! [`TypeRef::Name`] does **not** carry the path — the body lowering collects a
//! qualified type's path from the node's direct tokens, and a qualifier is a
//! child node — so [`path_of_type`] reads the written path *and* the anchors
//! from the node's own source text: [`segment_tokens`] recovers the identifier
//! runs, skipping whitespace, dots and comments, and refuses any non-identifier
//! shape. `window . abstract` is legal TypeScript and is why a naive
//! "last segment by length" anchor is not enough.
//!
//! A node with fewer than two identifier runs is a simple name and is not this
//! rule's question, so `number` and `Box<number>` cost one short scan.
//!
//! # Deliberate boundaries (all missing diagnostics, never a wrong one)
//!
//! Each source below is the reference's answer, not its silence (probed
//! DevEco 26.0.0.851 / TS 4.9.5 strict, 2026-10-08):
//!
//! * **heritage clauses** — `interface I extends ns.Missing {}` is reference
//!   2694 and silent here: the body HIR lowers no heritage type reference;
//! * **unresolved heads** — `type T = nope.abstract;` is reference 2503;
//! * **ambient (unimported) containers** — the resolver answers import bindings
//!   only, so an ambient `global.missing` stays silent;
//! * **cross-module message fidelity** — a namespace reached through another
//!   module's named export reports `Namespace 'NS' has no exported member 'x'.`
//!   while the reference spells the module-qualified symbol. Code and anchor
//!   are the reference's; only the container spelling differs, and for the
//!   reported case (a **default-exported** namespace such as the SDK's
//!   `window`) the two agree;
//! * **whole-module heads** — `import * as ns from './lib'; ns.Missing` is
//!   reported only when the target's export table is complete (no `export *`
//!   row), because an incomplete table cannot prove absence;
//! * **declarations that own no body `Def`** — the rule walks the lowered
//!   bodies' type-reference arenas, so a qualified name the body HIR does not
//!   lower is never seen: a `type` alias annotation, an interface member's
//!   type, a class/struct **field** annotation, any declaration of a
//!   **namespace body**, and a class member whose body is **empty**. A class
//!   member with a body is walked, its parameter annotations included — the
//!   shape reports.

use crate::analysis::body::{TypeRef, TypeRefId};
use crate::analysis::diagnostics::{Diagnostic, DiagnosticCode, Severity};
use crate::analysis::scope::scope_chain;
use crate::analysis::symbol::{Symbol, SymbolKind};
use crate::text::{TextPosition, TextRange};

use super::Context;

/// The port the qualified-member rule reads a container **outside the checked
/// file** through.
///
/// The rule is a pure function of one file's lowering and its bound scope
/// ([`super::type_diagnostics`]); the declaration an import binding resolves
/// to lives behind the module graph and the snapshot, which the analysis layer
/// owns. This trait is that boundary: the checker asks the question in terms
/// of the written path, and the adapter
/// ([`crate::analysis::qualified_members`]) answers it, exactly like
/// [`NominalEnv`](crate::analysis::ty::NominalEnv) does for named-type
/// structure.
pub trait QualifiedMemberResolver {
    /// What the container the written dotted `container` path names says about
    /// a member spelling `member`.
    ///
    /// Every arm is an honest report rather than a guess:
    /// [`MemberPresence::Absent`] is a claim about a **complete** member set and
    /// becomes TS 2694, while [`MemberPresence::Unknown`] — an unresolvable
    /// head, a declaration whose text or member list is incomplete — stops the
    /// walk silently.
    fn member(&self, container: &str, member: &str) -> MemberPresence;
}

/// One answer of [`QualifiedMemberResolver::member`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MemberPresence {
    /// The container provably declares no member of that name.
    Absent,
    /// The container declares the member, and the member is itself a container
    /// of this rule (a nested namespace or an enum), so a deeper segment is
    /// read against it.
    Container,
    /// The container declares the member, but the member is no container of
    /// this rule (a class, an interface, a value): a deeper segment belongs to
    /// the reference's 2713/2702 family and stays silent here.
    Opaque,
    /// The container, its member list, or the member's own kind cannot be
    /// proved.
    Unknown,
}

/// One step of the walk: the member is provably absent, or it is present and
/// here is the container the next segment would be read against.
enum MemberStep<'a> {
    Absent,
    Present(Container<'a>),
}

/// The container the segments walked so far proved, plus the member list the
/// next segment is read against.
enum Container<'a> {
    /// A namespace/enum declaration of the checked file: every member group of
    /// the **merged** declarations of that name, so `namespace A { … }`
    /// written twice is one container.
    Local {
        group: Vec<&'a Symbol>,
        /// The container's declared qualified path, as the message spells it.
        path: String,
    },
    /// A container the resolver proved outside the checked file, named by the
    /// **written** path (the resolver reads the deeper segments against the
    /// same written path).
    Imported { path: String },
    /// A member that is present but is no container of this rule (a class, a
    /// field, a value): a deeper segment is not provable, so the walk refuses
    /// instead of guessing a code.
    Opaque,
}

impl<'a> Container<'a> {
    fn path(&self) -> &str {
        match self {
            Container::Local { path, .. } | Container::Imported { path } => path,
            Container::Opaque => "",
        }
    }

    /// What this container says about `segment`, or `None` when it proves
    /// nothing (the segment cannot be answered against a complete member list,
    /// or this container is not one a deeper segment can be read against).
    fn member(
        &self,
        segment: &str,
        resolver: Option<&dyn QualifiedMemberResolver>,
    ) -> Option<MemberStep<'a>> {
        match self {
            Container::Local { group, path } => {
                if !group
                    .iter()
                    .flat_map(|symbol| symbol.children.iter())
                    .any(|child| child.name == segment)
                {
                    return Some(MemberStep::Absent);
                }
                let next: Vec<&'a Symbol> = group
                    .iter()
                    .flat_map(|symbol| symbol.children.iter())
                    .filter(|child| child.name == segment && is_container(child.kind))
                    .collect();
                if next.is_empty() {
                    return Some(MemberStep::Present(Container::Opaque));
                }
                Some(MemberStep::Present(Container::Local {
                    group: next,
                    path: join(path, segment),
                }))
            }
            Container::Imported { path } => match resolver?.member(path, segment) {
                MemberPresence::Absent => Some(MemberStep::Absent),
                MemberPresence::Container => Some(MemberStep::Present(Container::Imported {
                    path: join(path, segment),
                })),
                MemberPresence::Opaque => Some(MemberStep::Present(Container::Opaque)),
                MemberPresence::Unknown => None,
            },
            Container::Opaque => None,
        }
    }
}

/// The declaration kinds a deeper qualified segment can be read against: a
/// namespace declares qualified members, and an enum declares the members
/// `A.B` names. Everything else is the reference's 2713/2702/2749 family,
/// which this rule deliberately does not report.
fn is_container(kind: SymbolKind) -> bool {
    matches!(kind, SymbolKind::Namespace | SymbolKind::Enum)
}

fn join(container: &str, segment: &str) -> String {
    let mut path = String::with_capacity(container.len() + segment.len() + 1);
    path.push_str(container);
    path.push('.');
    path.push_str(segment);
    path
}

impl Context<'_> {
    /// Report TS 2694 for every qualified type name of every lowered body
    /// whose container provably lacks a segment.
    ///
    /// One pass over the defs' type-reference arenas, in arena order, so the
    /// result is deterministic and the pipeline's
    /// [`finalize`](crate::analysis::diagnostics::finalize) keeps one report
    /// per occurrence. `resolver` is `None` on the snapshot-less entry, which
    /// leaves the local container half working (that half needs nothing but
    /// the file itself) and every imported head silent.
    pub(super) fn check_qualified_members(
        &self,
        resolver: Option<&dyn QualifiedMemberResolver>,
        out: &mut Vec<Diagnostic>,
    ) {
        for index in 0..self.map.def_count() {
            let def = self.def(index);
            for (position, ty) in def.body.type_refs.iter().enumerate() {
                let Some(range) = def
                    .source_map
                    .type_ref_range(TypeRefId::from_index(position))
                else {
                    continue;
                };
                match ty {
                    TypeRef::Name(_) => {
                        if let Some(diagnostic) =
                            self.qualified_member(path_of_type(self.source, range), resolver)
                        {
                            out.push(diagnostic);
                        }
                    }
                    // A generic's base is the written path in front of its
                    // type-argument list; the arena holds no separate entry for
                    // it, so the base range is read off the generic's own text.
                    TypeRef::Generic { .. } => {
                        let Some(base_range) = generic_base_range(self.source, range) else {
                            continue;
                        };
                        if let Some(diagnostic) =
                            self.qualified_member(path_of_type(self.source, base_range), resolver)
                        {
                            out.push(diagnostic);
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    /// The one qualified name written at `range`, or `None` when that text is
    /// not a qualified name at all.
    ///
    /// The **written** path is read from the node's own text rather than from
    /// the lowered [`TypeRef::Name`]: the lowering collects a qualified type's
    /// path from the node's *direct* tokens, and a qualifier is a child node, so
    /// `window.WindowStage` lowers to `Name("WindowStage")` — the head is not in
    /// the HIR at all. The text is the one reading that is right by
    /// construction, and it is the same reading the anchor comes from.
    fn qualified_member(
        &self,
        path: Option<(String, Vec<TextRange>)>,
        resolver: Option<&dyn QualifiedMemberResolver>,
    ) -> Option<Diagnostic> {
        let (path, tokens) = path?;
        let segments: Vec<&str> = path.split('.').collect();
        let mut container = self.head_container(tokens[0].start(), segments[0])?;
        for (index, segment) in segments.iter().enumerate().skip(1) {
            match container.member(segment, resolver)? {
                MemberStep::Absent => {
                    return Some(Diagnostic::new(
                        DiagnosticCode::TypeNamespaceMemberMissing,
                        Severity::Error,
                        tokens[index],
                        format!(
                            "Namespace '{}' has no exported member '{segment}'.",
                            container.path()
                        ),
                    ));
                }
                MemberStep::Present(next) => container = next,
            }
        }
        None
    }

    /// The container the head segment of a qualified type name names at
    /// `position`, in the **namespace meaning** of the occurrence.
    ///
    /// The lexical scope chain is walked innermost first, and within one scope
    /// a symbol named `head` decides only when it names a namespace meaning: a
    /// namespace/enum declaration is the local container, an import binding is
    /// the resolver's question. Any other declaration of that name (a class, an
    /// interface, a type alias, a parameter, a value) is skipped and the search
    /// keeps walking outward, because the reference resolves the left-hand side
    /// of a qualified name in the namespace meaning — verified against the
    /// reference, where an inner class/interface/type/parameter named `A` in
    /// front of a module-level `namespace A` still reports through the outer
    /// namespace.
    ///
    /// When the chain proves no container the head is refused: an ambient
    /// (unimported) container is not this rule's question, and a name spelled
    /// relative to an enclosing namespace (`B.missing` inside `namespace A`) is
    /// not reached either, because the declarations of a namespace body own no
    /// body `Def` and a qualified name written inside one is never walked (see
    /// the module docs' boundaries).
    fn head_container(&self, position: TextPosition, head: &str) -> Option<Container<'_>> {
        for scope in scope_chain(self.scope, position) {
            for symbol in scope.symbols_at(position) {
                if symbol.name != head {
                    continue;
                }
                match symbol.kind {
                    SymbolKind::Namespace | SymbolKind::Enum => {
                        let group: Vec<&Symbol> = scope
                            .symbols_at(position)
                            .filter(|symbol| symbol.name == head && is_container(symbol.kind))
                            .collect();
                        return Some(Container::Local {
                            group,
                            path: head.to_string(),
                        });
                    }
                    SymbolKind::Import => {
                        return Some(Container::Imported {
                            path: head.to_string(),
                        });
                    }
                    _ => continue,
                }
            }
        }
        None
    }
}

/// The written qualified path of one type node's own text: the segments joined
/// with `.`, and each segment's token range — or `None` when the text is not a
/// dotted path (fewer than two identifier runs, or a shape the scanner refuses).
///
/// The lowered [`TypeRef::Name`] of a qualified type is not usable here: a
/// qualified type node holds its qualifier as a **child node**, and the body
/// lowering collects the path from the node's direct tokens, so
/// `window.WindowStage` lowers to `Name("WindowStage")` and `ns.Missing<number>`
/// to `Generic { base: "Missing" }` — the head never reaches the HIR. The
/// node's own text is the one reading that is right by construction, and it is
/// the same reading the anchor comes from.
fn path_of_type(source: &str, range: TextRange) -> Option<(String, Vec<TextRange>)> {
    let tokens = segment_tokens(source, range)?;
    if tokens.len() < 2 {
        return None;
    }
    let mut path = String::new();
    for token in &tokens {
        if !path.is_empty() {
            path.push('.');
        }
        let start = u32::from(token.start()) as usize;
        let end = u32::from(token.end()) as usize;
        path.push_str(source.get(start..end)?);
    }
    Some((path, tokens))
}

/// The base part of a [`TypeRef::Generic`]'s range: the written path in front
/// of the type-argument list's `<`, or `None` when the range holds no
/// top-level `<` at all (a shape that cannot spell a generic).
fn generic_base_range(source: &str, range: TextRange) -> Option<TextRange> {
    let base = u32::from(range.start());
    let slice = source.get(base as usize..u32::from(range.end()) as usize)?;
    let mut depth = 0usize;
    for (offset, byte) in slice.bytes().enumerate() {
        match byte {
            b'<' if depth == 0 => {
                return Some(TextRange::new(range.start(), (base + offset as u32).into()));
            }
            b'<' | b'(' | b'[' | b'{' => depth += 1,
            b'>' | b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    None
}

/// The identifier-token ranges of one type node's own text, in source order.
///
/// A qualified type node holds its qualifier as a child node and its `Ident`
/// tokens are the member's, so the identifier runs of the node's text — not the
/// lowered path — are the written segments. Whitespace and comments are skipped
/// (`window /* c */ . abstract` is legal TypeScript), and any shape that is
/// neither an identifier run, trivia, nor a `.` refuses the whole name rather
/// than guessing an anchor: a string or template token cannot come from a
/// qualified type node.
///
/// `None` when the slice is not a valid slice of the source at a token
/// boundary or a refused shape is met; the caller then reports nothing for that
/// name.
fn segment_tokens(source: &str, range: TextRange) -> Option<Vec<TextRange>> {
    let base = u32::from(range.start());
    let slice = source.get(base as usize..u32::from(range.end()) as usize)?;
    let mut tokens = Vec::new();
    let mut chars = slice.char_indices().peekable();
    while let Some((offset, character)) = chars.next() {
        match character {
            character if is_identifier_start(character) => {
                let start = offset;
                let mut end = offset + character.len_utf8();
                while let Some((next_offset, next)) = chars.peek().copied() {
                    if !is_identifier_continue(next) {
                        break;
                    }
                    chars.next();
                    end = next_offset + next.len_utf8();
                }
                tokens.push(TextRange::new(
                    (base + start as u32).into(),
                    (base + end as u32).into(),
                ));
            }
            character if character.is_whitespace() || character == '.' => {}
            '/' => match chars.peek().copied() {
                // `//` runs to the end of the line.
                Some((_, '/')) => {
                    for (_, next) in chars.by_ref() {
                        if next == '\n' {
                            break;
                        }
                    }
                }
                // `/*` runs to its closing `*/` (or to the range's end).
                Some((_, '*')) => {
                    chars.next();
                    let mut previous = '\0';
                    for (_, next) in chars.by_ref() {
                        if previous == '*' && next == '/' {
                            break;
                        }
                        previous = next;
                    }
                }
                _ => return None,
            },
            _ => return None,
        }
    }
    Some(tokens)
}

/// TypeScript's identifier-start test, read loosely: the ASCII word characters
/// TypeScript accepts plus every non-ASCII alphabetic character, so a unicode
/// identifier the parser accepted is a segment the anchor still finds.
fn is_identifier_start(character: char) -> bool {
    character == '_' || character == '$' || character.is_alphabetic()
}

fn is_identifier_continue(character: char) -> bool {
    character == '_' || character == '$' || character.is_alphanumeric()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::ty::diagnostics::type_diagnostics;
    use crate::syntax::{ParseConfig, parse_with_config};

    fn range_of(source: &str, needle: &str) -> TextRange {
        let start = source.find(needle).expect("the needle is in the source") as u32;
        TextRange::new(start.into(), (start + needle.len() as u32).into())
    }

    fn slice(source: &str, range: TextRange) -> &str {
        &source[u32::from(range.start()) as usize..u32::from(range.end()) as usize]
    }

    #[test]
    fn segment_tokens_reads_the_paths_segments_and_nothing_else() {
        let source = "window.abstract";
        let whole = range_of(source, "window.abstract");
        let tokens = segment_tokens(source, whole).expect("tokens");
        assert_eq!(
            tokens
                .iter()
                .map(|token| slice(source, *token))
                .collect::<Vec<_>>(),
            ["window", "abstract"]
        );

        // Spaced, line-broken and commented spellings are one path to the
        // parser, so the anchor must find the same segments in all of them.
        for spelling in [
            "window . abstract",
            "window /* c */ . abstract",
            "window\n.abstract",
            "outer . inner . leaf",
        ] {
            let tokens = segment_tokens(spelling, range_of(spelling, spelling)).expect("tokens");
            assert_eq!(tokens.len(), spelling.split('.').count(), "{spelling}");
        }

        // A unicode segment and a `$`-spelled one are identifiers too.
        let unicode = "命名空间.成员";
        assert_eq!(
            segment_tokens(unicode, range_of(unicode, unicode))
                .expect("tokens")
                .len(),
            2
        );
    }

    #[test]
    fn segment_tokens_refuses_shapes_that_are_no_qualified_name() {
        // A string token cannot come from a qualified name: refused instead of
        // anchoring inside the literal.
        assert!(segment_tokens("'s'.b", range_of("'s'.b", "'s'.b")).is_none());
        // A `?` is no part of a qualified type name either.
        assert!(segment_tokens("a?b", range_of("a?b", "a?b")).is_none());
        // An unterminated block comment swallows the member, so the scanner
        // finds fewer runs than the path has segments and the caller refuses.
        let unterminated = "a./* unterminated";
        let tokens = segment_tokens(unterminated, range_of(unterminated, unterminated))
            .expect("the scan itself is total");
        assert_eq!(slice(unterminated, tokens[0]), "a");
        assert_eq!(tokens.len(), 1, "the member was swallowed by the comment");
    }

    #[test]
    fn generic_base_range_stops_at_the_type_argument_list() {
        let source = "ns.Missing<number>";
        let base =
            generic_base_range(source, range_of(source, "ns.Missing<number>")).expect("base");
        assert_eq!(slice(source, base), "ns.Missing");
        assert!(generic_base_range("ns.Box", range_of("ns.Box", "ns.Box")).is_none());
    }

    /// The TS 2694 reports of one snapshot-less run over `source`.
    fn reports(source: &str) -> Vec<Diagnostic> {
        type_diagnostics(&parse_with_config(source, ParseConfig::arkts()))
            .into_iter()
            .filter(|diagnostic| diagnostic.code == DiagnosticCode::TypeNamespaceMemberMissing)
            .collect()
    }

    #[test]
    fn a_local_container_reports_the_path_walked_so_far() {
        // The local half needs no resolver; the snapshot-less entry binds the
        // file's scope itself. The head is the module-level `A`, and the second
        // segment is a container `A` declares, so the message names `A.B`.
        let source = "declare namespace A { namespace B { class C {} } }\n\
                      function f(value: A.B.missing): void {}\n";
        let diagnostics = reports(source);
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert_eq!(
            diagnostics[0].message,
            "Namespace 'A.B' has no exported member 'missing'."
        );
        assert_eq!(
            diagnostics[0].range,
            range_of(source, "missing"),
            "the anchor is the missing segment"
        );
    }

    /// The rule reads the written path from the node's text, because the
    /// lowered `TypeRef::Name` of a qualified type is only its **last** segment
    /// (the qualifier is a child node). This is the regression that kept the
    /// rule silent for every qualified name before the text became the source.
    #[test]
    fn the_written_path_comes_from_the_node_text_not_the_lowered_segment() {
        let source = "declare namespace Geometry { class Point {} }\n\
                      function f(value: Geometry.missing): void {}\n";
        let diagnostics = reports(source);
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert_eq!(
            diagnostics[0].message,
            "Namespace 'Geometry' has no exported member 'missing'."
        );
    }

    /// Every shape whose annotation the body HIR does not lower: the rule must
    /// never report inside one (it cannot prove absence from an annotation it
    /// never read), and none of these sources is answered.
    ///
    /// A module-level `type` alias is **not** in this list any more:
    /// lowered its right-hand side into the body HIR (see
    /// `analysis::body::alias_type_ref`), so the annotation is now read and the
    /// rule answers it — pinned by
    /// [`a_module_level_type_alias_annotation_is_lowered_and_reports`].
    ///
    /// Nor is a **member** annotation: 's shared member surface lowers an
    /// interface property's and a class field's annotation into the module arena
    /// so the checker and the editor's member read consume one fact, and the rule
    /// walks them now — pinned by [`a_lowered_member_annotation_reports`]. What
    /// stays here is the annotation no lowering reaches at all.
    #[test]
    fn declarations_without_a_body_def_are_not_walked() {
        for source in [
            // A namespace body's declaration.
            "declare namespace A { class C {} }\nnamespace N { function f(x: A.missing): void {} }\n",
            // A class member's parameter annotation (a member *body* the member
            // surface does not carry: it lowers property annotations only).
            "declare namespace A { class C {} }\nclass E { m(x: A.missing): void {} }\n",
        ] {
            assert_eq!(reports(source).len(), 0, "{source:?}");
        }
    }

    /// The member annotations 's shared member surface made readable: an
    /// interface property and a class field are walked by the rule now, and the
    /// reference answers both with the same 2694 it answers a `type` alias with
    /// (probe against DevEco 26.0.0.851 with `declare namespace A { class C {} }`
    /// as the head declaration: `interface I { p: A.missing; }` and
    /// `class E { p: A.missing = source; }` each report
    /// `Namespace 'A' has no exported member 'missing'.` on `missing`).
    #[test]
    fn a_lowered_member_annotation_reports() {
        for source in [
            "declare namespace A { class C {} }\ninterface I { p: A.missing; }\n",
            "declare namespace A { class C {} }\nclass E { p: A.missing = source; }\n",
        ] {
            let diagnostics = reports(source);
            assert_eq!(diagnostics.len(), 1, "{source:?}: {diagnostics:?}");
            assert_eq!(
                diagnostics[0].message,
                "Namespace 'A' has no exported member 'missing'."
            );
            assert_eq!(
                diagnostics[0].range,
                range_of(source, "missing"),
                "the anchor is the missing segment"
            );
        }
    }

    ///  made a module-level `type` alias's right-hand side a lowered,
    /// read annotation, so the rule is entitled to prove absence there: the
    /// alias shape moved out of
    /// [`declarations_without_a_body_def_are_not_walked`] and reports like any
    /// other annotation the body HIR reads.
    #[test]
    fn a_module_level_type_alias_annotation_is_lowered_and_reports() {
        let source = "declare namespace A { class C {} }\ntype T = A.missing;\n";
        let diagnostics = reports(source);
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert_eq!(
            diagnostics[0].message,
            "Namespace 'A' has no exported member 'missing'."
        );
        assert_eq!(
            diagnostics[0].range,
            range_of(source, "missing"),
            "the anchor is the missing segment"
        );
    }

    /// The shape reports: a class member with a **body** is walked,
    /// parameter annotations included.
    #[test]
    fn a_class_member_body_reports_its_parameter_annotation() {
        let source = "declare namespace A { class C {} }\n\
                      export default class E {\n  \
                        m(x: A.missing): void {\n    return;\n  }\n}
";
        let diagnostics = reports(source);
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert_eq!(
            diagnostics[0].range,
            range_of(source, "missing"),
            "the anchor is the missing segment"
        );
    }
}
