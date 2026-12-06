//! The member-request context of a caret: whether the caret sits in a
//! **parameter's type annotation**, and which members the enclosing
//! declaration's body reads through that parameter.
//!
//! A member request after `.`/`?.` asks for the members of its receiver, and
//! the receiver's *kind* decides what those members are. In a type position the
//! receiver names a **type** — `function onWindowStageCreate(windowStage:
//! window.|)` asks which types `window` publishes, not which values a `window`
//! instance carries — so two questions the caret's own declaration can answer
//! rank the candidates:
//!
//! * [`ParameterContext`] — the caret sits inside one parameter's type
//!   annotation ([`Parameter::type_range`](crate::syntax::ast::Parameter)), so
//!   the receiver's **declaration types** come before its value members; and
//! * its `used_members` — the enclosing declaration's body reads members
//!   through that parameter (`windowStage.loadContent('pages/Index')`), so a
//!   candidate type that declares one of the names the body is observed to use
//!   comes before a candidate type that does not.
//!
//! This module is **syntactic and pure**: it reads the caret file's own outline
//! ([`Item`]) and token stream and answers exactly those two questions. It never
//! resolves a declaration, never reads another file, and never orders anything
//! itself — the caller asks the shared resolver whether a candidate declares an
//! observed member ([`MemberContext::tier`] takes that answer as an argument).
//! The evidence is therefore a *hint on top of the shared member surface*, never
//! a second member model, and it can only reorder candidates: nothing here
//! removes one.
//!
//! A caret outside a parameter's type annotation
//! ([`MemberContext::in_type_annotation`] is `false`) leaves the candidate order
//! untouched.
//!
//! # Bounds and residuals
//!
//! * The usage scan reads the file's token run once and considers only the
//!   `parameter . member` triples whose object token lies inside the enclosing
//!   declaration's own **body**, so it is bounded by that body and never walks
//!   a project.
//! * Only **parameters** carry the evidence. A variable, field or return-type
//!   annotation is a type position too, but nothing in the caret's declaration
//!   observes a *parameter* there, so those requests keep the shared surface's
//!   own order.
//! * A destructured parameter (`{ x }: window.Foo`) binds no single name, so its
//!   annotation still ranks the declared types first while its usage evidence is
//!   empty.
//! * No scope is modeled inside the body: a nested declaration that shadows the
//!   parameter's name contributes its own member reads to the same bucket. The
//!   evidence is a ranking hint, so a shadowed read can only over-promote a
//!   legal candidate, never invent or drop one.
//! * A read the tokens cannot spell (a computed access) contributes nothing,
//!   and a candidate whose declaration the resolver cannot read stays a legal
//!   candidate in the middle tier — never disappears.

use crate::syntax::ast::{Item, ItemKind};
use crate::syntax::{Token, TokenKind};
use crate::text::TextRange;

/// The parameter whose type annotation holds the caret, with the member names
/// the enclosing declaration's body reads through it.
pub(crate) struct ParameterContext {
    /// The member names the body spells as `name . member` / `name ?. member`
    /// through this parameter, in first-use order and deduplicated.
    used_members: Vec<String>,
}

impl ParameterContext {
    /// The member names the enclosing declaration's body reads through the
    /// parameter, in first-use order, deduplicated. Empty when the declaration
    /// has no body to read (an overload signature, a declaration file), reads no
    /// member through the parameter, or binds the parameter by pattern.
    pub(crate) fn used_members(&self) -> &[String] {
        &self.used_members
    }
}

/// The member-request context of a caret: a parameter's type annotation when
/// the caret sits in one, nothing otherwise.
pub(crate) struct MemberContext {
    parameter: Option<ParameterContext>,
}

impl MemberContext {
    /// The context of the caret at byte `offset` in the outline `items` of the
    /// caret's own file, read from that file's `tokens` and `text`.
    ///
    /// `items` and `tokens` must come from one parse/lex of `text` — the
    /// caller's own caret and outline — and `offset` must be a clamped byte
    /// offset into it.
    pub(crate) fn at(items: &[Item], tokens: &[Token], text: &str, offset: usize) -> MemberContext {
        MemberContext {
            parameter: parameter_at(items, tokens, text, offset),
        }
    }

    /// Whether the caret sits in some parameter's type annotation: the request
    /// is a **type position**, where the receiver's declared types rank before
    /// its value members.
    pub(crate) fn in_type_annotation(&self) -> bool {
        self.parameter.is_some()
    }

    /// The member names the parameter holding the caret is read with in its
    /// declaration's body, in first-use order. Empty when the caret is not in a
    /// type annotation or the declaration has no readable body.
    pub(crate) fn used_members(&self) -> &[String] {
        self.parameter
            .as_ref()
            .map_or(&[], |parameter| parameter.used_members())
    }

    /// The relevance tier of a member candidate of **this** request: `0` for a
    /// declaration type the caret's parameter is observed to be read with a
    /// member of, `1` for another declaration type, `2` for a value member.
    ///
    /// `supported` is the caller's answer to "does this candidate's declaration
    /// declare a name in [`used_members`](Self::used_members)?" from the shared
    /// member surface; `false` is what a candidate the resolver cannot read
    /// answers, so unprovable evidence never demotes a legal type below the
    /// declared-type tier. Only meaningful for a request whose
    /// [`in_type_annotation`](Self::in_type_annotation) holds — a member request
    /// outside a type annotation keeps its own order.
    pub(crate) fn tier(&self, kind: ItemKind, supported: bool) -> u8 {
        match (names_a_type(kind), supported) {
            (false, _) => 2,
            (true, true) => 0,
            (true, false) => 1,
        }
    }
}

/// Whether `kind` declares a name a **type position** can spell: a class,
/// struct, interface, ArkTS annotation, enum, type alias or namespace.
///
/// A namespace is a type-name prefix (`ohos.ability.Foo`) and an enum names a
/// type, so both are types here. The value declarations — a function, a
/// field/method, a `const`/`let`/`var`, an enum member, an object literal — are
/// not: in a type annotation they are simply not what the user is writing, so
/// they rank behind every declared type instead of being offered first.
pub(crate) fn names_a_type(kind: ItemKind) -> bool {
    matches!(
        kind,
        ItemKind::Class
            | ItemKind::Struct
            | ItemKind::Interface
            | ItemKind::Annotation
            | ItemKind::Enum
            | ItemKind::TypeAlias
            | ItemKind::Namespace
    )
}

/// The innermost parameter whose type annotation holds `offset`, with its
/// usable-member evidence. `None` when the caret is in no parameter's type
/// annotation.
///
/// The walk prunes on each item's own span, so only the declarations that hold
/// the caret are inspected; the innermost containing declaration wins, exactly
/// as the enclosing-type lookup does.
fn parameter_at(
    items: &[Item],
    tokens: &[Token],
    text: &str,
    offset: usize,
) -> Option<ParameterContext> {
    items.iter().find_map(|item| {
        if !covers(item.range, offset) {
            return None;
        }
        parameter_of(item, tokens, text, offset)
            .or_else(|| parameter_at(&item.members, tokens, text, offset))
    })
}

/// The parameter of `item` whose type annotation holds `offset`, if any, with
/// the member names `item`'s body reads through it.
fn parameter_of(
    item: &Item,
    tokens: &[Token],
    text: &str,
    offset: usize,
) -> Option<ParameterContext> {
    let parameter = item
        .signature
        .as_ref()?
        .parameters
        .iter()
        .find(|parameter| {
            parameter
                .type_range
                .is_some_and(|range| covers(range, offset))
        })?;
    let name = parameter.binding.name.clone().unwrap_or_default();
    // Only a declared body holds usage evidence: an overload signature or a
    // declaration-file member has none, and the request keeps its tiers.
    let used_members = item
        .body_range
        .map(|body| used_members(tokens, text, body, &name))
        .unwrap_or_default();
    Some(ParameterContext { used_members })
}

/// Whether `range` holds `offset`, its **end included**: the caret at the
/// annotation's right edge (`x: window.|)`, or at the end of a declaration whose
/// closing bracket is not written yet) is still the annotation being written,
/// not the position after it.
fn covers(range: TextRange, offset: usize) -> bool {
    let start = u32::from(range.start()) as usize;
    let end = u32::from(range.end()) as usize;
    start <= offset && offset <= end
}

/// Whether `offset` lies **strictly** inside `range`. The usage scan asks this
/// of a token's start: a triple that begins exactly at the body's end is outside
/// the body.
fn contains(range: TextRange, offset: usize) -> bool {
    let start = u32::from(range.start()) as usize;
    let end = u32::from(range.end()) as usize;
    start <= offset && offset < end
}

/// The member names `tokens` spells as `name . member` or `name ?. member`
/// inside `body`, in first-use order and deduplicated.
///
/// The triple must sit inside `body` and the member must be an identifier
/// token, so the scan reads only direct member reads of that exact name; it
/// never interprets the source and never resolves anything.
fn used_members(tokens: &[Token], text: &str, body: TextRange, name: &str) -> Vec<String> {
    let mut used: Vec<String> = Vec::new();
    for triple in tokens.windows(3) {
        let [object, access, member] = triple else {
            continue;
        };
        if !contains(body, u32::from(object.range.start()) as usize) {
            continue;
        }
        if !matches!(access.kind, TokenKind::Dot | TokenKind::QuestionDot) {
            continue;
        }
        if member.kind != TokenKind::Ident || token_text(text, object) != Some(name) {
            continue;
        }
        let Some(member) = token_text(text, member) else {
            continue;
        };
        if !used.iter().any(|seen| seen == member) {
            used.push(member.to_string());
        }
    }
    used
}

/// The token's source text; `None` when its range is not on a character
/// boundary, which cannot happen for lexer-produced tokens.
fn token_text<'a>(text: &'a str, token: &Token) -> Option<&'a str> {
    text.get(u32::from(token.range.start()) as usize..u32::from(token.range.end()) as usize)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::{lex, parse};

    const NAMESPACE: &str = "\
namespace window {
  export interface WindowStage {
    loadContent(path: string): void;
  }
  export interface Window {
    name: string;
  }
  export function getLastWindow(): Window;
}
";

    /// The context of the caret written as `|` in `source` (the marker is
    /// removed before the parse, so offsets are the source's own); a source
    /// without the marker puts the caret at its very end.
    fn context_of(source: &str) -> MemberContext {
        let offset = source.find('|').unwrap_or(source.len());
        let text = source.replacen('|', "", 1);
        let items = parse(&text).module.items;
        let tokens = lex(&text).tokens;
        MemberContext::at(&items, &tokens, &text, offset)
    }

    /// The usage evidence as `&str`s, for comparison with a literal.
    fn used(context: &MemberContext) -> Vec<&str> {
        context.used_members().iter().map(String::as_str).collect()
    }

    #[test]
    fn the_caret_in_a_parameter_type_annotation_is_a_type_position() {
        let boundary = context_of(&format!(
            "{NAMESPACE}function f(windowStage: window.|) {{\n  windowStage.loadContent('pages/Index');\n}}\n"
        ));
        assert!(boundary.in_type_annotation());
        assert_eq!(used(&boundary), ["loadContent"]);
        // A caret inside a complete annotation, and one at an annotation whose
        // closing bracket is not written yet, are the same question.
        for source in [
            format!("{NAMESPACE}function f(windowStage: window.Window|Stage) {{}}\n"),
            format!("{NAMESPACE}function f(x: window.|)"),
            format!("{NAMESPACE}function f(x: window.|);\n"),
            format!("{NAMESPACE}function f(x: window.|, other: number) {{}}\n"),
            format!("{NAMESPACE}function f(x: window."),
        ] {
            assert!(
                context_of(&source).in_type_annotation(),
                "the caret is in the annotation: {source:?}"
            );
        }
        // A caret in the parameter *name* is not in its annotation.
        assert!(
            !context_of(&format!(
                "{NAMESPACE}function f(windowSt|age: window.WindowStage) {{}}\n"
            ))
            .in_type_annotation()
        );
    }

    #[test]
    fn a_caret_outside_a_parameter_type_annotation_has_no_context() {
        // A value position, a body position, and a variable annotation (which
        // carries no parameter evidence).
        for source in [
            format!("{NAMESPACE}const w = window.|;\n"),
            format!("{NAMESPACE}function f() {{\n  window.|x\n}}\n"),
            format!(
                "{NAMESPACE}function f(windowStage: window.WindowStage) {{\n  windowStage.|loadContent('x');\n}}\n"
            ),
            format!("{NAMESPACE}let stage: window.|;\n"),
        ] {
            assert!(
                !context_of(&source).in_type_annotation(),
                "not a parameter type annotation: {source:?}"
            );
        }
    }

    #[test]
    fn the_usage_scan_reads_only_the_parameters_own_reads() {
        let source = format!(
            "{NAMESPACE}function f(windowStage: window.Window|Stage, other: window.Window) {{\n  other.name;\n  windowStage.loadContent('a');\n  windowStage?.loadContent('b');\n  windowStage.loadContent('c');\n  windowStage.name;\n  helper(windowStage.loadContent);\n}}\n"
        );
        let context = context_of(&source);
        assert_eq!(used(&context), ["loadContent", "name"]);
        // A body that reads nothing through the parameter answers no evidence,
        // so every legal candidate keeps its own tier.
        let unused = context_of(&format!(
            "{NAMESPACE}function f(windowStage: window.WindowStage) {{\n  other.loadContent('a');\n}}\n"
        ));
        assert!(used(&unused).is_empty());
        // A parameter bound by pattern still ranks the declared types first; it
        // simply spells no name to look for.
        let pattern = context_of(&format!(
            "{NAMESPACE}function f({{ stage }}: window.|) {{\n  stage.loadContent('a');\n}}\n"
        ));
        assert!(pattern.in_type_annotation());
        assert!(used(&pattern).is_empty());
    }

    #[test]
    fn a_nested_parameter_annotation_wins_over_its_container() {
        let source = format!(
            "{NAMESPACE}function outer(windowStage: window.WindowStage) {{\n  function inner(inner: window.|) {{\n    inner.loadContent('x');\n  }}\n  windowStage.loadContent('y');\n}}\n"
        );
        let context = context_of(&source);
        assert!(context.in_type_annotation());
        // The innermost declaration's parameter, and only its own body reads.
        assert_eq!(used(&context), ["loadContent"]);
    }

    #[test]
    fn the_tier_policy_puts_declared_types_first_and_supported_types_before_the_rest() {
        let context = context_of(&format!(
            "{NAMESPACE}function f(windowStage: window.|) {{\n  windowStage.loadContent('x');\n}}\n"
        ));
        assert_eq!(context.tier(ItemKind::Interface, true), 0);
        assert_eq!(context.tier(ItemKind::Interface, false), 1);
        assert_eq!(context.tier(ItemKind::Namespace, false), 1);
        assert_eq!(context.tier(ItemKind::TypeAlias, false), 1);
        assert_eq!(context.tier(ItemKind::Function, true), 2);
        assert_eq!(context.tier(ItemKind::Field, true), 2);
        assert_eq!(context.tier(ItemKind::EnumMember, true), 2);
        assert_eq!(context.tier(ItemKind::Const, true), 2);
        // Which kinds declare a type name at all is the classifier's question.
        assert!(!names_a_type(ItemKind::Function));
        assert!(!names_a_type(ItemKind::EnumMember));
        assert!(names_a_type(ItemKind::Enum));
    }
}
