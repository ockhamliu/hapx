//! The SDK surface model: the structured types, the constants, the parsed
//! declaration module and the pure declaration-shape helpers. No method here
//! reads a snapshot, a module graph or the provider.

use std::collections::HashSet;
use std::sync::Arc;

use crate::analysis::module_graph::LoadedModule;
use crate::analysis::query::ParsedFile;
use crate::analysis::receiver::{CallResult, declaration_result};
use crate::syntax::ast::{AccessorKind, Item, ItemKind};
use crate::syntax::typed_ast::declarations::{
    ClassExpression, ContainerDecl, HeritageRelation, NodeRef,
};
use crate::syntax::{GreenElement, GreenNode, SyntaxKind, Token, TokenKind};
use crate::text::{TextPosition, TextRange};

/// Hard bound on the `extends` edges one member surface follows (including the
/// first base). Hitting it marks the surface incomplete rather than silently
/// shortening it. Chosen well above the real ArkUI chain depth (a component
/// attribute class extends `CommonMethod`, one edge) while keeping a
/// pathological or cyclic declaration graph bounded.
pub const MAX_HERITAGE_DEPTH: usize = 8;

/// Hard bound on the `type` alias edges one member face expands through
/// A real SDK alias chain is one or two hops (`ResourceStr` →
/// its union, `Length` → its union), so eight is far above every measured
/// chain while still bounding a pathological one. Hitting the bound keeps the
/// alias unexpanded and marks the face incomplete — the fail-closed direction,
/// never a partial member list.
///
/// The bound is shared: `analysis::sdk_types` reads the same number when it
/// expands an alias for inference, so the surface and the interner stop
/// at the same hop and one alias cannot be expanded by one consumer and
/// refused by the other for a different depth.
pub const MAX_ALIAS_DEPTH: usize = 8;

/// Hard bound on the members one surface lists, across every base. Above every
/// real ArkUI attribute class' own members plus `CommonMethod`'s (the largest
/// measured chain is under 200); hitting it marks the surface incomplete.
pub const MAX_SURFACE_MEMBERS: usize = 512;

/// Hard bound on the ambient names one completion list offers for a prefix.
/// The names are the graph's sorted, deduplicated set, so the truncation is a
/// deterministic prefix of the matching names.
pub const MAX_AMBIENT_COMPLETIONS: usize = 256;

/// Type names the language defines without a declaration, so a reference to
/// one is fully modelled even though it resolves to no declaration.
pub(super) const INTRINSIC_TYPES: &[&str] = &[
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
    "this",
    "true",
    "false",
];

/// Why a surface is not `complete`: the model could not read part of it, and
/// said so instead of inventing an answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Degradation {
    /// An `extends` base named no resolvable declaration.
    UnresolvedBase,
    /// An `extends` or `type` alias cycle was cut.
    HeritageCycle,
    /// [`MAX_HERITAGE_DEPTH`], [`MAX_ALIAS_DEPTH`] or [`MAX_SURFACE_MEMBERS`]
    /// cut the traversal.
    TraversalBound,
    /// [`MAX_SURFACE_MEMBERS`] cut the member list.
    MemberBound,
    /// A generic base was traversed with fewer written arguments than it
    /// declares (`extends Base` for `Base<T>`), so its unbound parameters
    /// cannot be substituted. A base whose arguments *are* written
    /// (`extends Base<string>`) is substituted and produces no degradation.
    GenericInstantiation,
    /// A member's declared type is a bare, unbound type parameter.
    TypeParameter,
    /// A declared type named no declaration and is not an intrinsic type, or
    /// the declaration gives no type at all.
    UnresolvedType,
    /// A direct call to the signature hands out a **wrapper** — its `async`
    /// promise, an explicit `Promise<T>`, a `T[]`/tuple annotation — so the
    /// inner type's members are **not** the call result's members and this walk
    /// projected none ([`crate::analysis::receiver::CallResult`]).
    WrappedResult,
}

/// Hard bound on the nesting depth one type expression is read to. A deeper
/// expression degrades to [`SurfaceType::Opaque`] rather than recursing without
/// bound, so a pathological annotation can never drive the reader into a stack
/// overflow.
pub const MAX_TYPE_DEPTH: usize = 24;

/// A structured type expression, as a declaration wrote it.
///
/// This is the surface's tree model of a type: enough structure for inference
/// to walk named, array, tuple, union, intersection, function and object types,
/// with every expression the reader does not model kept verbatim as
/// [`Opaque`](SurfaceType::Opaque) rather than invented. `Missing` is a type the
/// declaration does not state at all.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum SurfaceType {
    /// A named reference, possibly qualified and possibly applied:
    /// `number`, `ui.Want`, `Array<Want>`.
    Name {
        path: Vec<String>,
        args: Vec<SurfaceType>,
    },
    /// `T[]`.
    Array(Box<SurfaceType>),
    /// `[A, B?]`. An optional element `B?` reads as `B | undefined`, the union
    /// the `?` denotes, because the tree has no per-element optional flag.
    Tuple(Vec<SurfaceType>),
    /// `A | B`.
    Union(Vec<SurfaceType>),
    /// `A & B`.
    Intersection(Vec<SurfaceType>),
    /// `(a: A) => B`.
    Function {
        parameters: Vec<SurfaceType>,
        ret: Box<SurfaceType>,
    },
    /// A literal type, kept as written (`'x'`, `1`, `true`).
    Literal(String),
    /// An object type literal: `{ a: A; b?: B }`.
    Object(Vec<SurfaceMemberShape>),
    /// A bare name bound by the enclosing declaration's type parameters.
    Parameter(String),
    /// A type expression the reader does not model, collapsed to one line.
    Opaque(String),
    /// No type at all (a recovery annotation, an unannotated member).
    Missing,
}

impl SurfaceType {
    /// The written type expression as one line — the same rendering the
    /// surface's consumer-facing text (`detail`, hover headlines) is built
    /// from, so a caller that shows a type does not format a second spelling.
    pub fn display(&self) -> String {
        super::type_parser::render_surface_type(self)
    }
}

/// One member of a [`SurfaceType::Object`] literal.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SurfaceMemberShape {
    pub name: String,
    pub ty: SurfaceType,
    pub optional: bool,
    /// Whether the object member was written with callable method syntax
    /// (`name(...): T`) rather than as a value property (`name: (...) => T`).
    pub method: bool,
}

/// One parameter of a rendered callable signature, as the declaration wrote it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SurfaceParameter {
    /// The declared parameter slice, collapsed to one line: `value: number`,
    /// `a?: string`, `...args: any[]`.
    pub label: String,
    /// Whether the declaration marks it optional (`?`) or gives it a default.
    pub optional: bool,
    /// Whether it is a `...` rest parameter.
    pub rest: bool,
    /// The declared initializer, when it has one.
    pub default: Option<String>,
    /// The parameter's declared type, read structurally; [`SurfaceType::Missing`]
    /// when the declaration gives none.
    pub ty: SurfaceType,
}

/// One rendered callable signature: everything the declaration states.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SurfaceSignature {
    /// `name(params): return`, or `(params): return` for a nameless call
    /// signature / `constructor(params)` for a constructor.
    pub label: String,
    /// The declaration's **rendered surface text** from its name through the
    /// parameter list's closing `)`: `run(value: number)`,
    /// `pair<T, U>(x: T, y: U)`, `(content?: string)` for a nameless call
    /// signature, `constructor(value: number)`.
    ///
    /// This is the surface reader's rendering, not necessarily the literal
    /// source bytes, and whether the class's type parameters have already been
    /// substituted depends on **how the declaration was reached**: the reader
    /// substitutes them when it walked a generic reference, so `g(x: T)` on
    /// `Base<T>` renders `g(x: number)` when read on
    /// `Sub extends Base<number>`, while `members_of` reads a declaration
    /// directly and leaves `Box<number>`'s own `m(x: T)` as written. A consumer
    /// that needs a faithful surface for one instantiation must therefore decide
    /// for itself whether the text it holds spells a type parameter — the
    /// nominal adapter does exactly that.
    ///
    /// **Construction-point contract.** At the `render_callable` construction
    /// point — a class/interface member, a same-scope function group or a
    /// `constructor` — [`label`](Self::label) is exactly this field followed by
    /// the declared return type (`": {return_type}"`, empty when there is none),
    /// because both are built from one rendering of the declaration. A consumer
    /// that must not show a return type — signature help's overload header
    ///  — therefore keeps the declaration's own text through this
    /// field. The declared parameter texts travel in
    /// [`SurfaceParameter::label`].
    ///
    /// **The function-typed-member exception** is the synthesized signature of a
    /// member whose declared type is a function type (the printer projection's
    /// `member_signatures`): there the relation does not hold. Such a member has
    /// no callable header of its own (the function type erased the declared
    /// parameter names), so this field is the closest honest value,
    /// `name(<parameter types>)`, while [`label`](Self::label) stays the whole
    /// declared function type — `fn(number)` versus `(x: number) => void`.
    /// Nothing reads this field on that path today: its only reader takes the
    /// `render_callable` construction point. A future consumer that preferred
    /// this field without checking the construction point would degrade
    /// `(x: number) => void` to `fn(number)`, which is why the exception is
    /// recorded here rather than left to the projection's own comment.
    pub declaration_label: String,
    pub parameters: Vec<SurfaceParameter>,
    /// The declared return type, collapsed; `None` when the declaration gives
    /// none (constructors, untyped members).
    pub return_type: Option<String>,
    /// The declared return type, read structurally;
    /// [`SurfaceType::Missing`] when the declaration gives none.
    pub ret: SurfaceType,
    /// The signature's declaration carried a brace body (an implementation).
    ///
    /// A bodyless declaration is an **overload signature** a caller may
    /// select; a body is the implementation, which the reference never
    /// considers for an external call. Overload selection filters on this
    /// field; presentation keeps every rendered signature.
    pub has_body: bool,
    /// The accessor keyword when this callable is a getter or setter.
    pub accessor: Option<AccessorKind>,
    /// The callable's own declared type-parameter names (`<T, U>`), in source
    /// order, so a per-candidate instantiation can bind them from the call
    /// site's arguments. Defaults are not part of the surface.
    pub type_parameters: Vec<String>,
    /// The declared `extends` constraint for each type parameter in
    /// [`type_parameters`](Self::type_parameters), in source order. `None` when
    /// the parameter has no constraint. Parallel to `type_parameters`.
    pub type_parameter_constraints: Vec<Option<SurfaceType>>,
    /// Whether a direct call to this signature hands out `ret` itself or a
    /// **wrapper** around it — an `async` declaration's promise, an explicit
    /// `Promise<T>`, a `T[]`/tuple annotation.
    ///
    /// Read **once**, in the declaring module, by the shared conclusion
    /// ([`crate::analysis::receiver::declaration_result`]) and carried here so
    /// a consumer in another file reads the same answer instead of re-deciding
    /// it from a signature it only sees the rendered form of.
    pub result: CallResult,
}

/// A resolved declaration: the module that owns it, its own name token, and
/// the rendered declaration line the features show.
#[derive(Clone, Debug)]
pub struct SurfaceDecl {
    /// The module declaring it (an SDK file for the SDK surface).
    pub module: Arc<LoadedModule>,
    /// The declared name; `None` for a whole-module surface.
    pub name: Option<String>,
    pub kind: ItemKind,
    /// The declaration's own name token (empty for a whole-module surface).
    pub name_range: TextRange,
    /// The declaration's full span.
    pub range: TextRange,
    /// The brace body's span when the declaration has one. A bodyless
    /// function/method signature and an interface member have none, which is
    /// what tells an overload implementation from a declaration and an
    /// abstract member from a concrete one.
    pub body_range: Option<TextRange>,
    /// Whether the declaration is abstract: an `interface`/`annotation` (no
    /// instance body at all) or a `class`/`struct` whose header spells the
    /// `abstract` modifier. The implementation query answers concrete classes
    /// and structs only, so this fact has to survive the surface projection.
    pub is_abstract: bool,
    /// The rendered declaration line: kind + name (+ heritage / signature /
    /// annotation). This is what completion's `detail` and hover's headline
    /// show, so both features say the same thing.
    pub headline: String,
    /// Whether this stands for a whole imported module (`import * as ns`).
    pub module_surface: bool,
    /// The containing declaration's own name token, `None` at module top level.
    /// This is the owning type's identity, which is exactly the key a reverse
    /// heritage/implementation index is built on.
    pub parent_name_range: Option<TextRange>,
    /// The ItemTree index path of the declaration inside its module.
    pub(super) path: Vec<usize>,
    /// The index path of the declaration's container (`[]` at top level).
    pub(super) parent: Vec<usize>,
}

/// One heritage entry of a class/interface declaration: the relation its
/// clause spelled and the written base type.
///
/// `extends` is inheritance and `implements` is a contract; both establish the
/// subtype edge an implementation query follows, while only `extends`
/// contributes inherited members. The surface publishes both so a consumer
/// never re-scans the declaration's text.
#[derive(Clone, Debug)]
pub struct HeritageBase {
    /// Whether the clause was `implements` rather than `extends`.
    pub implements: bool,
    /// The base as written, read structurally.
    pub written: SurfaceType,
}

/// One member of a resolved type: its name, kind, rendered detail, and the
/// signatures the declaration gives it.
#[derive(Clone, Debug)]
pub struct SurfaceMember {
    pub name: String,
    pub kind: ItemKind,
    /// Instantiated generic owner, shared by the members of its declaration.
    /// Hover renders this type when it displays a qualified member.
    pub owner: Option<Arc<SurfaceType>>,
    /// Rendered detail: a callable's signature label, a property's
    /// `name: Type`, or a nested declaration's kind + name.
    pub detail: String,
    /// Completion keeps the written annotation when resolution degrades;
    /// hover/detail retains the explicit `unknown` projection.
    pub completion_detail: String,
    /// Every signature of a merged overload group, in source order; empty for
    /// a non-callable member.
    pub signatures: Vec<SurfaceSignature>,
    /// The member declaration's identity.
    pub declaration: SurfaceDecl,
    /// Whether the member came from an `extends` base rather than the type
    /// itself.
    pub inherited: bool,
    /// Whether the declaration marks the member optional (`name?: T`,
    /// `name?(): T`).
    pub optional: bool,
    /// The member's type, read structurally: the declared property type for a
    /// value member, the function type built from `signatures` for a callable
    /// member, or the member's own qualified declaration name for a nested
    /// declaration.
    pub ty: SurfaceType,
}

impl SurfaceMember {
    /// Whether a hover headline names the owning type. Members synthesized from
    /// anonymous object type aliases use the alias path as their parent marker;
    /// named class/interface members have a child item path.
    pub(crate) fn qualifies_owner(&self) -> bool {
        self.declaration.path != self.declaration.parent
    }
}

/// One overload's declaration, its stable identity and its own annotation facts
///
/// A `.d.ts` repeats a function group's JSDoc once per overload, and different
/// overloads may carry different `@since`/`@syscap`/`@atomicservice` blocks.
/// Carrying the declaration beside the facts lets a consumer decide about
/// **that** overload (an availability diagnostic at a call site selects the
/// overload it resolved) instead of the group's first block.
#[derive(Clone, Debug)]
pub struct OverloadAnnotations {
    /// The overload's own declaration.
    pub declaration: SurfaceDecl,
    /// The overload's stable identity: exactly
    /// `DeclIdentity::of(&declaration)`, because the item path already
    /// separates the group's overloads.
    pub identity: super::annotations::DeclIdentity,
    /// The overload's own raw annotation facts.
    pub facts: std::sync::Arc<super::annotations::DeclAnnotations>,
}

/// The members one type/namespace declaration offers, in source order.
#[derive(Clone, Debug)]
pub struct MemberSurface {
    pub members: Vec<SurfaceMember>,
    /// Whether an index signature can accept names absent from `members`.
    pub(crate) has_index_signature: bool,
    /// Whether the type is `Object`, whose member list is only the modelled
    /// prototype subset and therefore cannot reject an unlisted key.
    pub(crate) allows_unlisted_keys: bool,
    /// Whether every member was read from a declaration and every base
    /// resolved, with no bound hit and no unmodelled generic instantiation.
    pub complete: bool,
    /// The degradations that made it incomplete, in traversal order.
    pub degraded: Vec<Degradation>,
}

impl MemberSurface {
    /// The first member spelling `name`.
    pub fn member(&self, name: &str) -> Option<&SurfaceMember> {
        self.members.iter().find(|member| member.name == name)
    }
}

/// The property-key value a static member name denotes.
///
/// Strings use the parser's one escape-decoding contract. Numeric literals are
/// converted to their property-key value so `16`, `0x10`, `16.0` and `'16'`
/// compare alike. Invalid recovery tokens remain unmodelled.
pub(crate) fn canonical_member_name(kind: TokenKind, text: &str) -> Option<String> {
    match kind {
        TokenKind::Ident => Some(text.to_owned()),
        TokenKind::String => Some(crate::syntax::tree::unquote_string(text).into()),
        TokenKind::Number | TokenKind::BigInt => numeric_member_name(kind, text),
        _ => None,
    }
}

fn numeric_member_name(kind: TokenKind, text: &str) -> Option<String> {
    let cleaned = text.chars().filter(|ch| *ch != '_').collect::<String>();
    let value = if kind == TokenKind::BigInt {
        cleaned.strip_suffix('n')?
    } else {
        cleaned.as_str()
    };
    let lower = value.to_ascii_lowercase();
    if let Some((digits, radix)) = lower
        .strip_prefix("0x")
        .map(|digits| (digits, 16))
        .or_else(|| lower.strip_prefix("0o").map(|digits| (digits, 8)))
        .or_else(|| lower.strip_prefix("0b").map(|digits| (digits, 2)))
    {
        return u128::from_str_radix(digits, radix)
            .ok()
            .map(|value| value.to_string());
    }
    if kind == TokenKind::BigInt {
        let digits = value.trim_start_matches('0');
        return Some(if digits.is_empty() {
            "0".to_owned()
        } else {
            digits.to_owned()
        });
    }
    let value = value
        .parse::<f64>()
        .ok()
        .filter(|value| value.is_finite())?;
    // ECMAScript Number::toString uses decimal notation from 1e-6 inclusive
    // up to 1e21 exclusive, then scientific notation for the remaining range.
    const DECIMAL_MIN: f64 = 1e-6;
    const DECIMAL_MAX: f64 = 1e21;
    Some(if value == 0.0 {
        "0".to_owned()
    } else if (DECIMAL_MIN..DECIMAL_MAX).contains(&value.abs()) {
        format!("{value}")
    } else {
        let formatted = format!("{value:e}");
        let (mantissa, exponent) = formatted
            .split_once('e')
            .expect("Rust scientific formatting always has an exponent");
        let exponent = exponent
            .parse::<i32>()
            .expect("Rust scientific formatting always has an integer exponent");
        format!("{mantissa}e{exponent:+}")
    })
}

#[cfg(test)]
mod member_name_tests {
    use super::*;

    #[test]
    fn canonical_member_names_use_property_key_values() {
        for (kind, text, expected) in [
            (TokenKind::String, r#"'left'"#, "left"),
            (TokenKind::String, r#"'l\u0065ft'"#, "left"),
            (TokenKind::String, r#"'16'"#, "16"),
            (TokenKind::Number, "16", "16"),
            (TokenKind::Number, "16.0", "16"),
            (TokenKind::Number, "0x10", "16"),
            (TokenKind::Number, "1e21", "1e+21"),
            (TokenKind::Number, "1.23e-6", "0.00000123"),
            (TokenKind::Number, "1e-6", "0.000001"),
            (TokenKind::Number, "1e-7", "1e-7"),
            (TokenKind::BigInt, "16n", "16"),
        ] {
            assert_eq!(
                canonical_member_name(kind, text).as_deref(),
                Some(expected),
                "{text}"
            );
        }
    }
}

/// The call signatures a declaration offers.
#[derive(Clone, Debug)]
pub struct SignatureSurface {
    /// Every overload, in source order.
    pub signatures: Vec<SurfaceSignature>,
    pub complete: bool,
    pub degraded: Vec<Degradation>,
}

/// The per-path parsed declaration module: the graph's `LoadedModule` (for
/// identity, spans and the ItemTree) plus the AST outline and its tokens, so
/// the resolver reads the lossless declaration text once per request.
pub(super) struct ModuleText {
    pub(super) module: Arc<LoadedModule>,
    pub(super) parsed: Arc<ParsedFile>,
    pub(super) tokens: Arc<[Token]>,
}

impl ModuleText {
    pub(super) fn text(&self) -> &str {
        self.module.document.text()
    }

    pub(super) fn items(&self) -> &[Item] {
        &self.parsed.output.module.items
    }

    pub(super) fn item_at(&self, path: &[usize]) -> Option<&Item> {
        let mut current = self.items().get(*path.first()?)?;
        for index in &path[1..] {
            current = current.members.get(*index)?;
        }
        Some(current)
    }

    pub(super) fn tokens_in(&self, range: TextRange) -> &[Token] {
        tokens_between(&self.tokens, range)
    }
}

/// The significant tokens of `range`, in source order.
pub(super) fn tokens_between(tokens: &[Token], range: TextRange) -> &[Token] {
    let start = tokens.partition_point(|token| token.range.end() <= range.start());
    let end = tokens.partition_point(|token| token.range.start() < range.end());
    &tokens[start..end]
}

/// The declaration header span: the whole declaration for a nameless
/// declaration (a `.d.ts` method with no body), up to the body brace
/// otherwise.
pub(super) fn header_range(item: &Item) -> TextRange {
    TextRange::new(
        item.range.start(),
        item.body_range
            .map_or(item.range.end(), |body| body.start()),
    )
}

/// Whether a member of a `container` kind is offered by the member surface.
///
/// This is the predicate the projection's member builder applies
/// (`sdk_surface::members::own_members`); a consumer that needs a container's
/// members asks the projection for them ([`SdkSurface::members_of`]) rather
/// than re-walking an item, because the walk has branches this predicate alone
/// does not express (a namespace's `export { … }` rows, an annotated
/// declaration's value type).
pub(super) fn include_member(container: ItemKind, member: ItemKind) -> bool {
    match container {
        ItemKind::Class | ItemKind::Struct | ItemKind::Interface => {
            matches!(
                member,
                ItemKind::Field | ItemKind::Function | ItemKind::Class | ItemKind::Interface
            )
        }
        ItemKind::Enum => matches!(member, ItemKind::EnumMember),
        // An object literal offers its **methods** — the one declaration shape
        // its parser item records (`const f = { make(): Box { … } }`). Its
        // property values are expressions, not members of the literal.
        ItemKind::ObjectLiteral => matches!(member, ItemKind::Function),
        ItemKind::Namespace => !matches!(
            member,
            ItemKind::Import
                | ItemKind::Export
                | ItemKind::ExportAssignment
                | ItemKind::Statement
                | ItemKind::Expression
                | ItemKind::Block
                | ItemKind::Call
        ),
        _ => false,
    }
}

/// Whether an item is a **declaration** that introduces the name it carries.
/// An `import`/`export` statement carries a name too, but it is a binding site,
/// not a declaration: a search for the name must fall through to the binding.
/// An object literal is the same shape — it introduces no name of its own; its
/// methods carry the names — so a name search falls through to them.
pub(super) fn declares_name(kind: ItemKind) -> bool {
    !matches!(
        kind,
        ItemKind::Import
            | ItemKind::Export
            | ItemKind::ExportAssignment
            | ItemKind::Statement
            | ItemKind::Expression
            | ItemKind::Block
            | ItemKind::Call
            | ItemKind::ObjectLiteral
    )
}

/// Whether the search descends into an item's members. Function bodies are
/// deliberately excluded: a local declaration inside a function body is not a
/// module-level name the surface resolves.
pub(super) fn descends(kind: ItemKind) -> bool {
    matches!(
        kind,
        ItemKind::Namespace
            | ItemKind::Class
            | ItemKind::Struct
            | ItemKind::Interface
            | ItemKind::Enum
            | ItemKind::Const
            | ItemKind::Let
            | ItemKind::Var
            // An object literal is a declarator's own value: its methods are
            // reached through the declaration that holds it, so a search for a
            // declaration's span or name token must enter it.
            | ItemKind::ObjectLiteral
    )
}

/// The first item of `text`, pre-order in source order, satisfying `predicate`.
pub(super) fn find_path(
    text: &ModuleText,
    predicate: &dyn Fn(&Item) -> bool,
) -> Option<Vec<usize>> {
    let mut stack: Vec<Vec<usize>> = (0..text.items().len())
        .rev()
        .map(|index| vec![index])
        .collect();
    while let Some(path) = stack.pop() {
        let item = text.item_at(&path)?;
        if predicate(item) {
            return Some(path);
        }
        for (index, member) in item.members.iter().enumerate().rev() {
            if descends(member.kind) {
                let mut child = path.clone();
                child.push(index);
                stack.push(child);
            }
        }
    }
    None
}

/// The first item of `text`, pre-order in source order, whose **name token** is
/// exactly `range`.
///
/// Every member is a candidate, including the declaration kinds
/// [`descends`] does not open a body for: a namespace's `function` (`Hilog.info`)
/// or a class' method carries a declaration identity that the ambient index
/// publishes as a qualified name, and the identity must be locatable. Only a
/// member that *is* a container is entered, so a declaration inside a function
/// body still names nothing at module level ([`descends`]).
pub(super) fn find_path_by_name_range(text: &ModuleText, range: TextRange) -> Option<Vec<usize>> {
    let mut items = text.items();
    let mut path = Vec::new();
    loop {
        let index = items.iter().position(|item| {
            item.range.start() <= range.start() && range.end() <= item.range.end()
        })?;
        let item = &items[index];
        path.push(index);
        if item.name_range == Some(range) {
            return Some(path);
        }
        if !descends(item.kind) {
            return None;
        }
        items = &item.members;
    }
}

/// The declared type parameters of `item`, as the unbound-name set a member's
/// type display is checked against.
pub(super) fn type_parameter_set(text: &ModuleText, item: &Item) -> HashSet<String> {
    type_parameters_of(text, item).into_iter().collect()
}

/// The declared type parameters (`class C<T>`, `m<T>(…)`) in source order.
pub(super) fn type_parameters_of(text: &ModuleText, item: &Item) -> Vec<String> {
    type_parameters_with_constraints_of(text, item)
        .into_iter()
        .map(|(name, _)| name)
        .collect()
}

/// The declared type parameters with their `extends` constraints in source order.
/// Returns `Vec<(name, constraint_text)>` where `constraint_text` is `None` when
/// the parameter has no `extends` clause.
///
/// The constraint is kept **whole**, nested generics included: `T extends
/// Array<number>` yields `Array<number>`, never the head name `Array`. The
/// stream walked here is the split one built by
/// `sdk_surface::members::module_text_of`, where `>>` and `>>>` already became
/// one `>` each, so a single-level angle count closes a nested type-argument
/// list exactly where it is written. The constraint is then **sliced by
/// offset, not by captured tokens**: it can span any depth —
/// `Map<string, number>` carries an inner comma — and only its verbatim source
/// text is what the surface reader is fed, from the byte just after the
/// `extends` keyword to the terminator that
/// ends the parameter (a top-level comma, or the `>` that closes the list).
pub(super) fn type_parameters_with_constraints_of(
    text: &ModuleText,
    item: &Item,
) -> Vec<(String, Option<String>)> {
    let tokens = text.tokens_in(header_range(item));
    let Some(name_range) = item.name_range else {
        return Vec::new();
    };
    let Some(index) = tokens.iter().position(|token| token.range == name_range) else {
        return Vec::new();
    };
    let mut cursor = index + 1;
    if tokens
        .get(cursor)
        .is_some_and(|token| matches!(token.kind, TokenKind::Question | TokenKind::Exclamation))
    {
        cursor += 1;
    }
    if !tokens
        .get(cursor)
        .is_some_and(|token| token.kind == TokenKind::Lt)
    {
        return Vec::new();
    }
    let mut depth = 0usize;
    let mut results = Vec::new();
    let mut current_name: Option<String> = None;
    // The byte just after the current parameter's `extends` keyword, or `None`
    // while the parameter has no constraint. Its presence is the constraint
    // flag; the constraint text is the slice from here to the terminator.
    let mut constraint_start: Option<usize> = None;
    for token in &tokens[cursor..] {
        match token.kind {
            TokenKind::Lt => depth += 1,
            TokenKind::Gt => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    if let Some(name) = current_name.take() {
                        let end = usize::from(token.range.start());
                        let constraint = constraint_start.take().and_then(|start| {
                            let slice = text.text()[start..end].trim().to_string();
                            (!slice.is_empty()).then_some(slice)
                        });
                        results.push((name, constraint));
                    }
                    break;
                }
            }
            TokenKind::Comma if depth == 1 => {
                if let Some(name) = current_name.take() {
                    let end = usize::from(token.range.start());
                    let constraint = constraint_start.take().and_then(|start| {
                        let slice = text.text()[start..end].trim().to_string();
                        (!slice.is_empty()).then_some(slice)
                    });
                    results.push((name, constraint));
                }
            }
            TokenKind::Ident if depth == 1 && current_name.is_none() => {
                let name = token_text(text.text(), token);
                if !results.iter().any(|(existing, _)| existing == name) {
                    current_name = Some(name.to_string());
                }
            }
            TokenKind::Ident if depth == 1 && token_text(text.text(), token) == "extends" => {
                constraint_start = Some(usize::from(token.range.end()));
            }
            _ => {}
        }
    }
    results
}

/// Whether a member declaration marks itself optional: the `?` that follows
/// its name (`name?: T`, `name?(): T`).
pub(super) fn member_optional(text: &ModuleText, item: &Item) -> bool {
    let tokens = text.tokens_in(header_range(item));
    let Some(name_range) = item.name_range else {
        return false;
    };
    let Some(index) = tokens.iter().position(|token| token.range == name_range) else {
        return false;
    };
    tokens
        .get(index + 1)
        .is_some_and(|token| token.kind == TokenKind::Question)
}

/// The declared type annotation of a value/field declaration (the text after
/// the `:`), collapsed to one line.
pub(super) fn annotation_slice(text: &ModuleText, item: &Item) -> Option<String> {
    let tokens = text.tokens_in(header_range(item));
    let name_range = item.name_range?;
    let index = tokens.iter().position(|token| token.range == name_range)?;
    let mut cursor = index + 1;
    if tokens
        .get(cursor)
        .is_some_and(|token| matches!(token.kind, TokenKind::Question | TokenKind::Exclamation))
    {
        cursor += 1;
    }
    if !tokens
        .get(cursor)
        .is_some_and(|token| token.kind == TokenKind::Colon)
    {
        return None;
    }
    cursor += 1;
    let mut depth = 0i32;
    let mut first = None;
    let mut last = None;
    for token in &tokens[cursor..] {
        match token.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace | TokenKind::Lt => {
                depth += 1
            }
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace | TokenKind::Gt => {
                depth -= 1
            }
            TokenKind::Eq | TokenKind::Semi | TokenKind::Comma if depth == 0 => break,
            _ => {}
        }
        if first.is_none() {
            first = Some(token.range.start());
        }
        last = Some(token.range.end());
    }
    let (start, end) = (first?, last?);
    let slice = text
        .text()
        .get(u32::from(start) as usize..u32::from(end) as usize)?;
    Some(collapse(slice))
}

/// The right-hand side of a `type` alias declaration — the type expression
/// after its `=` — collapsed to one line, the same shape
/// [`annotation_slice`] hands the reader for an annotation.
///
/// The alias's own declaration range ends at the statement terminator
/// ([`Item::range`], which the alias parser closes after the `;`), so the
/// expression is the slice from the `=` token to that end, minus the
/// terminator. `None` for a declaration that is not a `type` alias, one whose
/// `=` the header does not carry (a parse recovery), and an empty expression —
/// every case in which this layer has nothing to read rather than an alias it
/// could expand.
pub(super) fn alias_rhs_slice(text: &ModuleText, item: &Item) -> Option<String> {
    if item.kind != ItemKind::TypeAlias {
        return None;
    }
    let tokens = text.tokens_in(item.range);
    let name_range = item.name_range?;
    let index = tokens.iter().position(|token| token.range == name_range)?;
    // `type X<T = U> = …`: the parameter list is the only thing between the
    // name and the `=`. Its brackets are counted rather than assumed absent so
    // a declaration-level `=` inside it cannot be mistaken for the alias's.
    let mut cursor = index + 1;
    if tokens
        .get(cursor)
        .is_some_and(|token| token.kind == TokenKind::Lt)
    {
        let mut depth = 0i32;
        while let Some(token) = tokens.get(cursor) {
            match token.kind {
                TokenKind::Lt => depth += 1,
                TokenKind::Gt => {
                    depth -= 1;
                    if depth == 0 {
                        cursor += 1;
                        break;
                    }
                }
                _ => {}
            }
            cursor += 1;
        }
    }
    let equals = tokens
        .get(cursor..)?
        .iter()
        .position(|token| token.kind == TokenKind::Eq)?
        + cursor;
    let start = usize::from(tokens.get(equals + 1)?.range.start());
    let end = usize::from(item.range.end());
    let slice = text.text().get(start..end)?;
    let slice = slice.trim().trim_end_matches(';').trim();
    (!slice.is_empty()).then(|| collapse(slice))
}

/// The source slices of a class/interface's `extends` clause, in source order.
/// An `implements` clause is not inheritance and terminates the list.
///
/// The clause entries are the typed declaration view's
/// ([`ContainerDecl::heritage`] / [`ClassExpression::heritage`]), not a second
/// token scan: this function only filters the `extends` relation and projects
/// each entry's source span to the collapsed spelling the surface has always
/// published. A recovered entry with an empty span contributes nothing.
pub(super) fn heritage_slices(text: &ModuleText, item: &Item) -> Vec<String> {
    heritage_slices_with_relation(text, item)
        .into_iter()
        .filter(|(implements, _)| !implements)
        .map(|(_, slice)| slice)
        .collect()
}

/// The source slices of **every** heritage clause entry, `extends` and
/// `implements` alike, each tagged with whether it was `implements`.
///
/// [`heritage_slices`] is this read filtered to inheritance; the implementation
/// query needs the contracts too, and both consumers read the same typed
/// clause entries rather than re-scanning the text.
pub(super) fn heritage_slices_with_relation(text: &ModuleText, item: &Item) -> Vec<(bool, String)> {
    let Some(node) = declaration_node(&text.parsed.output.green, item.range) else {
        return Vec::new();
    };
    let node_ref = NodeRef::new(&node, item.range.start());
    let entries = match node.kind() {
        SyntaxKind::ClassDeclaration
        | SyntaxKind::StructDeclaration
        | SyntaxKind::InterfaceDeclaration => {
            ContainerDecl::cast(node_ref).map(|decl| decl.heritage())
        }
        SyntaxKind::ClassExpression => ClassExpression::cast(node_ref).map(|decl| decl.heritage()),
        _ => None,
    };
    let mut slices = Vec::new();
    for entry in entries.unwrap_or_default() {
        let implements = entry.relation() == HeritageRelation::Implements;
        let range = entry.range();
        let Some(slice) = text
            .text()
            .get(usize::from(range.start())..usize::from(range.end()))
        else {
            continue;
        };
        let collapsed = collapse(slice);
        if !collapsed.is_empty() {
            slices.push((implements, collapsed));
        }
    }
    slices
}

/// The CST node whose range is exactly `range`.
///
/// Descent follows only the child whose range contains the target, so a lookup
/// is bounded by the tree depth and the sibling count on that path. The parser
/// builds every declaration item from a node with the same range, which is why
/// an exact match is the join key here (the same contract `analysis::body` and
/// `analysis::namespace` use for their item→node reads).
fn declaration_node(root: &GreenNode, range: TextRange) -> Option<GreenNode> {
    let mut current = root.clone();
    let mut start = TextPosition::default();
    loop {
        if TextRange::at(start, current.text_len()) == range
            && matches!(
                current.kind(),
                SyntaxKind::ClassDeclaration
                    | SyntaxKind::StructDeclaration
                    | SyntaxKind::InterfaceDeclaration
                    | SyntaxKind::ClassExpression
            )
        {
            return Some(current);
        }
        let mut offset = start;
        let mut next = None;
        for child in current.children() {
            let length = child.text_len();
            if let GreenElement::Node(node) = child {
                let child_range = TextRange::at(offset, length);
                if child_range.start() <= range.start() && range.end() <= child_range.end() {
                    next = Some((node, offset));
                    break;
                }
            }
            offset += length;
        }
        let (node, node_start) = next?;
        current = node;
        start = node_start;
    }
}

/// The function type a callable member's signatures denote: one signature is
/// that function type, several are their intersection (overloads).
pub(super) fn function_type(signatures: &[SurfaceSignature]) -> SurfaceType {
    let mut functions: Vec<SurfaceType> = signatures
        .iter()
        .map(|signature| SurfaceType::Function {
            parameters: signature
                .parameters
                .iter()
                .map(|parameter| parameter.ty.clone())
                .collect(),
            ret: Box::new(signature.ret.clone()),
        })
        .collect();
    match functions.len() {
        0 => SurfaceType::Missing,
        1 => functions.remove(0),
        _ => SurfaceType::Intersection(functions),
    }
}

/// The declared names along an index path, outermost first.
pub(super) fn qualified_names(text: &ModuleText, path: &[usize]) -> Vec<String> {
    let mut names = Vec::new();
    let mut prefix = Vec::new();
    for index in path {
        prefix.push(*index);
        if let Some(item) = text.item_at(&prefix)
            && let Some(name) = &item.name
        {
            names.push(name.clone());
        }
    }
    names
}

/// The `undefined` type: the second member an optional tuple element adds.
pub(super) fn undefined_name() -> SurfaceType {
    SurfaceType::Name {
        path: vec!["undefined".to_string()],
        args: Vec::new(),
    }
}

/// Record a degradation once, in first-seen order.
pub(super) fn push_degraded(degraded: &mut Vec<Degradation>, degradation: Degradation) {
    if !degraded.contains(&degradation) {
        degraded.push(degradation);
    }
}

/// Append `more` to `degraded`, keeping first-seen order and uniqueness.
pub(super) fn merge_degraded(degraded: &mut Vec<Degradation>, more: &[Degradation]) {
    for degradation in more {
        push_degraded(degraded, *degradation);
    }
}

/// Collapse whitespace runs to single spaces and trim.
pub(super) fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The **shared call-result conclusion** for one callable declaration, read off
/// the tokens of its own header: whether a direct call to it hands out its
/// declared return type or a **wrapper** around it.
///
/// This is the single place the surface asks
/// [`crate::analysis::receiver::declaration_result`] — it locates the
/// declaration's name token in `tokens` (the header slice
/// `render_callable` already lexed) and the shared rule reads the rest of the
/// head itself. The wrapper rule lives nowhere else: the navigation identity
/// axis, `hover` and `completion` all reach the same answer, and a nameless
/// signature (an interface's `(…): T` call signature, a constructor) or a
/// declaration whose name token the run does not carry answers
/// [`CallResult::Direct`].
pub(super) fn call_result_of(text: &ModuleText, item: &Item, tokens: &[Token]) -> CallResult {
    let Some(name_range) = item.name_range else {
        return CallResult::Direct;
    };
    let Some(name_index) = tokens.iter().position(|token| token.range == name_range) else {
        return CallResult::Direct;
    };
    declaration_result(tokens, text.text(), name_index)
}

/// The token's source text; `None`-free by construction (lexer ranges are on
/// character boundaries).
pub(super) fn token_text<'t>(text: &'t str, token: &Token) -> &'t str {
    let start = u32::from(token.range.start()) as usize;
    let end = u32::from(token.range.end()) as usize;
    text.get(start..end).unwrap_or_default()
}

/// Whether `item` is an abstract declaration: an `interface`/`annotation`, or
/// a `class`/`struct` whose header spells the `abstract` modifier.
///
/// The modifier is read from the declaration's own source slice (from `item`
/// start to its name token), because the typed outline records no modifier
/// flag. A recovered header that cannot be read is treated as abstract: an
/// implementation query must not claim a class it cannot prove concrete.
pub(super) fn declaration_is_abstract(text: &str, item: &Item) -> bool {
    if matches!(item.kind, ItemKind::Interface | ItemKind::Annotation) {
        return true;
    }
    if !matches!(item.kind, ItemKind::Class | ItemKind::Struct) {
        return false;
    }
    let start = usize::from(item.range.start());
    let Some(name_range) = item.name_range else {
        return true;
    };
    let end = usize::from(name_range.start());
    match text.get(start..end) {
        Some(header) => header
            .split(|ch: char| !(ch.is_alphanumeric() || ch == '_'))
            .any(|word| word == "abstract"),
        None => true,
    }
}
