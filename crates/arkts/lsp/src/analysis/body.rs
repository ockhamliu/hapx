//! Body lowering (ra-architecture §3.4, gap plan task package N4): every
//! top-level def-with-body — a function declaration or a variable
//! declarator's initializer — lowers from the lossless CST into its own
//! arena of expressions, patterns, and type references.
//!
//! The file's remaining top-level statements — bare calls, `if`/`for`/`try`
//! statements, … — lower into one synthetic **module body** (P4.4c), keyed
//! by [`LocalId::module_owner`]. The module level really does own statements
//! no declaration does, and the reference checks them exactly like a function
//! body: `function f(x: number) {}` followed by `f('x');` is TS 2345 at the
//! argument. The module body is deliberately *not* part of
//! [`BodyMap::defs`]: that slice is the ItemTree-owned def table the offset
//! index, the outline and the protocol layer read, so the module body travels
//! in its own slot and only inference and the checker — which iterate the
//! extended index ([`BodyMap::def_count`], [`BodyMap::def_at`]) — ever see
//! it. A top-level declaration keeps its own def (a function body, a
//! declarator initializer) and is therefore excluded from the module body;
//! `is_module_body_statement` is the predicate.
//!
//! Cost (an N8 input): the module body is a full extra def per file, so the
//! stage's inference work grows with the number of top-level statements. A
//! 23 KB file with 2000 top-level calls measured 0.37 ms → 11 ms for the
//! whole stage (P4.4c recon probe over the prototype, 2026-09-19); the
//! incremental layer will want the module body cached like any other body
//! rather than re-inferred per request.
//!
//! `Body` is the `DefWithBodyId` precursor in ID form: bodies are keyed by
//! the ItemTree [`LocalId`] the binder bridge supplies (`Scope.owner`,
//! task N3), plus the two keys no ItemTree entry owns — the synthetic
//! module body and a **class member** body, which is the `member`-th
//! callable member of the class declaration `class` ([`BodyOwner`]). A
//! member body is keyed that way because a class *declaration* does own an
//! ItemTree id while a member of it does not, and the member's own name is
//! not its identity: one member list holds every declaration of an overload
//! group under the same name, and only its position distinguishes them.
//! Struct, namespace and interface member bodies still stay out, because
//! their enclosing declaration is not a value this stage can name (see
//! [`BodyOwner::enclosing_class`] and the same migration headroom
//! `def_map::link_scopes` documents).
//!
//! Source map: the green tree carries no node pointers, so — like the
//! ItemTree — the HIR-ID ↔ syntax-pointer map is one exact
//! [`TextRange`] per arena entry, computed with a running cursor over the
//! lossless tree.

use std::collections::{HashMap, HashSet};
use std::hash::Hasher;
use std::sync::{Arc, OnceLock};

use crate::analysis::def_map::DefMap;
use crate::analysis::infer::Frame;
use crate::analysis::item_tree::{ItemTree, LocalId};
use crate::analysis::query::{
    ACCOUNTING_MARGIN_DIVISOR, LoweredFile, QueryCounters, QueryKind, allocation,
};
use crate::syntax::ParseOutput;
use crate::syntax::green::{GreenElement, GreenNode};
use crate::syntax::kind::SyntaxKind;
use crate::syntax::lexer::TokenKind;
use crate::syntax::tree::{self, child_nodes, children_with_ranges, unquote_string};
use crate::syntax::typed_ast::declarations::{
    ContainerDecl, HeritageRelation, IndexSignatureDecl, MemberBody, MemberHead, MemberKind,
    MemberRole as ViewMemberRole, MethodDecl, NodeRef, annotation_payload,
};
use crate::syntax::typed_ast::{
    AstNode, BindingElementRole, BindingPattern, FunctionType, TypeAnnotation, TypeExpr,
};
use crate::text::{TextPosition, TextRange};

/// Arena handle of one lowered expression.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ExprId(u32);

/// Arena handle of one lowered binding pattern.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PatId(u32);

/// Arena handle of one lowered type reference.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TypeRefId(u32);

impl ExprId {
    pub const fn index(self) -> usize {
        self.0 as usize
    }

    /// Reconstructs an id from its arena position (POD round trip).
    pub const fn from_index(index: usize) -> ExprId {
        ExprId(index as u32)
    }
}

impl PatId {
    pub const fn index(self) -> usize {
        self.0 as usize
    }

    pub const fn from_index(index: usize) -> PatId {
        PatId(index as u32)
    }
}

impl TypeRefId {
    pub const fn index(self) -> usize {
        self.0 as usize
    }

    /// Reconstructs an id from its arena position (POD round trip).
    ///
    /// The qualified-name rule walks a def's whole
    /// [`Body::type_refs`](Body) arena and needs its source range for every
    /// entry, exactly like the `ExprId`/`PatId` round trips.
    pub const fn from_index(index: usize) -> TypeRefId {
        TypeRefId(index as u32)
    }
}

/// One arena expression. Statement-level entries (`Decl`, `Return`, `If`,
/// …) carry no value; inference answers `undefined` for them so the façade
/// stays total at every lowered offset.
#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Error,
    Lit(Lit),
    Name(Box<str>),
    This,
    Array(Vec<ExprId>),
    Object(Vec<ObjectMember>),
    Member {
        object: ExprId,
        name: Option<Box<str>>,
        optional: bool,
    },
    Element {
        object: ExprId,
        index: ExprId,
        optional: bool,
    },
    Call {
        callee: ExprId,
        args: Vec<ExprId>,
        /// Explicit call-position type arguments (`id<number>(1)`), lowered
        /// from the call's `TypeArguments` node in source order. Empty when
        /// the source wrote none.
        type_args: Vec<TypeRefId>,
    },
    New {
        callee: ExprId,
        args: Vec<ExprId>,
        /// Explicit construct-position type arguments (`new Box<number>(1)`),
        /// lowered from the `new` expression's `TypeArguments` node in source
        /// order. Empty when the source wrote none.
        ///
        /// A `new` writes its arguments through the postfix call shape, so the
        /// list lives on the callee's `CallExpression` node rather than on the
        /// `NewExpression` itself (see the lowering's `SyntaxKind::NewExpression`
        /// arm).
        type_args: Vec<TypeRefId>,
    },
    Unary {
        op: UnaryOp,
        operand: ExprId,
    },
    Binary {
        op: BinOp,
        lhs: ExprId,
        rhs: ExprId,
    },
    Cond {
        cond: ExprId,
        then: ExprId,
        els: ExprId,
    },
    Assign {
        target: ExprId,
        value: ExprId,
    },
    Seq(Vec<ExprId>),
    Template(Vec<ExprId>),
    TaggedTemplate(Option<ExprId>),
    Spread(Option<ExprId>),
    Assert {
        inner: ExprId,
        ty: Option<TypeRefId>,
    },
    Arrow(Callable),
    Function(Callable),
    Block(Vec<ExprId>),
    Decl {
        kind: DeclKind,
        declarators: Vec<Declarator>,
    },
    Return(Option<ExprId>),
    If {
        cond: ExprId,
        branches: Vec<ExprId>,
    },
    While {
        cond: Option<ExprId>,
        body: Option<ExprId>,
    },
    DoWhile {
        body: Option<ExprId>,
        cond: Option<ExprId>,
    },
    For {
        init: Option<ExprId>,
        cond: Option<ExprId>,
        update: Option<ExprId>,
        body: Option<ExprId>,
    },
    ForIn {
        head: Option<ExprId>,
        iterable: Option<ExprId>,
        body: Option<ExprId>,
    },
    Try {
        block: Option<ExprId>,
        catch_binding: Option<PatId>,
        catch_block: Option<ExprId>,
        finally_block: Option<ExprId>,
    },
    Switch {
        discriminant: Option<ExprId>,
        cases: Vec<Case>,
    },
    Throw(Option<ExprId>),
    With {
        cond: Option<ExprId>,
        body: Option<ExprId>,
    },
    Labeled(Option<ExprId>),
    Empty,
    Component {
        call: ExprId,
        body: Option<ExprId>,
        attributes: Vec<ExprId>,
    },
    Paren(ExprId),
    Yield(Option<ExprId>),
}

/// A literal. Number/bigint literals parse during lowering; malformed ones
/// (the lexer already recovered them) lower to [`Expr::Error`].
#[derive(Debug, Clone, PartialEq)]
pub enum Lit {
    Number(f64),
    /// The decoded string value (quotes and simple escapes handled).
    Str(Box<str>),
    Bool(bool),
    /// Canonical decimal digits without the `n` suffix.
    BigInt(Box<str>),
    Null,
    Undefined,
    Regex,
}

/// One object literal member. A `method` member's `value` is an
/// [`Expr::Function`]. When the literal is lowered from its CST node the
/// member's structured `FunctionDeclaration` node is the callable
/// ([`BodyLower::object_member`]), so its parameters and return annotation are
/// the real ones; the token-path fallback (a literal inside a token-lowered
/// expression) still reports untyped parameters, because there is no member
/// node to read.
/// `range` spans the whole member (`name: value`, or the shorthand) and
/// `name_range` just its name: the reference anchors an excess-property
/// diagnostic at the former and a property-type diagnostic at the latter.
#[derive(Debug, Clone, PartialEq)]
pub struct ObjectMember {
    pub name: Option<Box<str>>,
    pub name_range: Option<TextRange>,
    pub value: ExprId,
    pub method: bool,
    pub range: TextRange,
}

/// One declared parameter: the binding pattern plus the shape markers the
/// source wrote for it.
///
/// The markers are recorded here, at lowering time, rather than being
/// re-derived from the CST later: the type core needs them to model call
/// arity and argument types (a parameter is optional when it has `?` **or**
/// a default initializer, and a `...` parameter absorbs any number of
/// trailing arguments). `optional` is the `?` marker, `default` a default
/// initializer, and `rest` the `...` marker; the three are independent
/// source facts (`...xs?: T[]` carries both `optional` and `rest` even
/// though the reference rejects it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Param {
    pub pat: PatId,
    pub optional: bool,
    pub default: bool,
    pub rest: bool,
    /// The default initializer expression (`= <expr>`), when the source wrote
    /// one. `default` is the marker the arity rule reads; this is the value the
    /// initializer evaluates to, which decides whether the parameter's binding
    /// can still be `undefined` inside the body: a default runs for an omitted
    /// **or explicitly `undefined`** argument, so the reference's type for
    /// `v: T | undefined = 1` is `T` while `v: T | undefined = undefined` keeps
    /// the union.
    pub initializer: Option<ExprId>,
}

impl Param {
    /// A parameter with no shape marker: the recovery paths that see tokens
    /// or a lone binding only, and the declarator body's own binding slot.
    pub const fn plain(pat: PatId) -> Self {
        Self {
            pat,
            optional: false,
            default: false,
            rest: false,
            initializer: None,
        }
    }

    /// Whether the parameter may be omitted at a call site.
    pub const fn is_optional(self) -> bool {
        self.optional || self.default
    }
}

/// Parameters and body of a callable expression.
#[derive(Debug, Clone, PartialEq)]
pub struct Callable {
    /// Async callables return a promise; thrown errors reject it instead of
    /// terminating the caller's flow.
    pub is_async: bool,
    /// Generator callables (`function*`, `async function*`, `*m()`) yield a
    /// `Generator`/`AsyncGenerator` as their effective return type, whatever
    /// the written annotation says. The missing-return family reads this to
    /// keep a `never` annotation from being treated as the callable's end type
    pub is_generator: bool,
    /// The declared name (named function declarations only).
    pub name: Option<Box<str>>,
    /// Declared type parameters (`<T, U extends V>`), in source order;
    /// `None` when the callable was lowered through the token path, which
    /// cannot see them (object-literal methods, recovered arrows).
    /// `Some(vec![])` is a callable that genuinely declares none — the
    /// distinction is what keeps a type-argument-count report from being
    /// invented for a declaration this stage never read.
    pub type_params: Option<Vec<TypeParamDecl>>,
    pub params: Vec<Param>,
    /// Annotated return type, when the source wrote one.
    pub ret: Option<TypeRefId>,
    /// Block body (`Expr::Block`) or expression body; `None` for recovered
    /// bodies.
    pub body: Option<ExprId>,
}

/// One declared type parameter of a callable (`<T extends C>`), lowered so the
/// checker can bind a call site's explicit type arguments to it positionally
/// and check them against its constraint.
///
/// The *name* is what makes `T` in an annotation a type parameter rather than
/// a named type reference; the constraint is an ordinary annotation in the
/// same def arena (`TypeRefId`), or `None` when the source wrote no
/// `extends` clause. [`Self::has_default`] records a `= Default` clause: it
/// bounds the type-argument *count* the reference accepts, so a call that
/// omits a defaulted trailing argument is legal
/// (`Expected 0-1 type arguments` rather than `Expected 1`).
#[derive(Debug, Clone, PartialEq)]
pub struct TypeParamDecl {
    pub name: Box<str>,
    pub constraint: Option<TypeRefId>,
    /// Whether the declaration wrote a `= Default` clause.
    pub has_default: bool,
}

/// One `switch` case: optional guard plus the case's statements.
#[derive(Debug, Clone, PartialEq)]
pub struct Case {
    pub expr: Option<ExprId>,
    pub body: Vec<ExprId>,
}

/// The `const`/`let`/`var` kind of a declaration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeclKind {
    Const,
    Let,
    Var,
}

/// One declarator of a declaration: pattern, annotation, initializer.
#[derive(Debug, Clone, PartialEq)]
pub struct Declarator {
    pub pattern: PatId,
    pub type_ref: Option<TypeRefId>,
    pub initializer: Option<ExprId>,
}

/// Prefix/postfix unary operators (the CST keeps the token; the typed shape
/// records the semantic operator for inference).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    Not,
    Neg,
    Plus,
    BitNot,
    Typeof,
    Void,
    Delete,
    Await,
    /// `++`/`--` in either position.
    IncDec,
}

/// Binary operators, including assignment (whose target/value pair infers
/// like an arithmetic op with the value's type).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Pow,
    Eq,
    Neq,
    StrictEq,
    StrictNeq,
    Lt,
    Gt,
    LtEq,
    GtEq,
    And,
    Or,
    Nullish,
    BitAnd,
    BitOr,
    BitXor,
    Shl,
    Shr,
    UShr,
    In,
    InstanceOf,
    /// A plain `=`. The reference's `getTypeAtFlowAssignment` treats it as a
    /// **definite** write: a union declaration reduces to the assigned type.
    Assign,
    /// A compound write (`+=`, `-=`, `*=`, …). The reference's
    /// `AssignmentKind.Compound` takes `getBaseTypeOfLiteralType` of the
    /// antecedent flow instead of the assigned type.
    AssignCompound,
    /// `??=`: a definite write whose flow walk also joins the skipped
    /// non-nullish path.
    AssignNullish,
    /// `||=`: a definite write whose flow walk also joins the skipped truthy
    /// path.
    AssignOr,
    /// `&&=`: a definite write whose flow walk also joins the skipped falsy
    /// path.
    AssignAnd,
}

/// One significant (non-trivia) token with its absolute range.
#[derive(Clone, Copy)]
struct Tok<'a> {
    kind: TokenKind,
    text: &'a str,
    range: TextRange,
}

impl Tok<'_> {
    fn is(self, kind: TokenKind) -> bool {
        self.kind == kind
    }
}

impl<'t> From<tree::SigToken<'t>> for Tok<'t> {
    fn from((token, range): tree::SigToken<'t>) -> Tok<'t> {
        Tok {
            kind: token_kind(token),
            text: token.text(),
            range,
        }
    }
}

/// Lowering depth cap: guards against pathological (but parseable) nesting
/// so arena construction stays total like the type core's construction.
///
/// The value is a stack bound, not a taste call. This walker recurses once per
/// nested expression, and the Pratt parser builds `a.b.c…`, `f()()()…` and
/// `1+1+…` chains with loops, so their depth is bounded by the input rather
/// than by the parser's recursion budget. The pre-fix walk overflowed at ~496
/// levels on an explicitly sized 2 MiB thread — the stack
/// `std::thread::spawn` gives and the one the server's worker pool uses —
/// i.e. ~4.2 KiB of frames per level, so the previous value of 512 sat just
/// *past* the crash and could not protect anything; 192 levels cost ~0.8 MiB
/// (a ~2.5× margin), and no legitimate source nests expressions anywhere near
/// that deep.
///
/// The earlier pipeline measurements (the unbudgeted pipeline dying at chain
/// length 496, the budgeted pipeline needing a 785 KiB stack at 192 levels and
/// the same 785 KiB at 5 000, and 192 being the first chain length whose
/// lowered body differs between this cap and the old 512) come from a
/// review-only probe that has since been removed, so they are **historical**,
/// not reproducible with the shipped tooling: `examples/nesting_probe.rs`
/// measures the parse route only and never lowers a body.
///
/// What is pinned today is the behavior itself, by `tests/syntax/deep_nesting.rs` on
/// an explicit 2 MiB thread:
/// `server_pipeline_survives_deep_input_on_a_two_mib_thread` runs the whole
/// pipeline — parse, item tree, lowering, inference, diagnostics — and keeps
/// legal `member`/`binary`/`callchain` chains silent at 5 000 while guarded
/// shapes report their depth diagnostic instead of aborting;
/// `deep_chains_do_not_change_item_tree_or_body_lowering` pins that a
/// 6 000-term chain leaves the item tree and the lowered body unchanged.
const MAX_LOWER_DEPTH: usize = 192;

/// One parameter group of a callable: the binding node, its span, the
/// annotation that follows it, and the shape markers seen for it (`?` after
/// the binding, `...` before it, `=` for a default initializer).
struct ParamGroup<'t> {
    element: GreenElement<'t>,
    range: TextRange,
    annotation: Option<(GreenElement<'t>, TextRange)>,
    optional: bool,
    rest: bool,
    default: bool,
    /// The default value's own node, captured when the depth-0 `=` token is
    /// followed by one (`= <expr>`); `None` for `= <tokens only>` and for a
    /// parameter without a default.
    default_value: Option<(GreenElement<'t>, TextPosition)>,
}

/// One binding pattern.
#[derive(Debug, Clone, PartialEq)]
pub enum Pat {
    Bind {
        name: Option<Box<str>>,
        ty: Option<TypeRefId>,
        mutable: bool,
    },
    Object {
        fields: Vec<(Option<Box<str>>, PatId)>,
        rest: Option<PatId>,
    },
    Array {
        elements: Vec<Option<PatId>>,
        rest: Option<PatId>,
    },
    Wild,
}

/// One parameter of a function **type** annotation (`(a: number, ...xs:
/// string[]) => void`): the annotation's type plus the shape markers the
/// source wrote for it. `?` and `...` are recorded exactly as on a declared
/// [`Param`], because the call relation reads them
/// (`analysis::ty::diagnostics`).
///
/// Parameter *names* are presentation, not type identity: the type core
/// erases them (see `ty::display`), but a relation message spells them, so
/// the enclosing [`TypeRef::Function`] keeps the declared names beside this
/// list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TypeParam {
    pub ty: TypeRefId,
    pub optional: bool,
    pub rest: bool,
}

/// A lowered type reference (the annotation side of a body).
#[derive(Debug, Clone, PartialEq)]
pub enum TypeRef {
    Name(Box<str>),
    Generic {
        base: Box<str>,
        args: Vec<TypeRefId>,
    },
    Array(TypeRefId),
    Tuple {
        fields: Vec<(TypeRefId, bool)>,
    },
    Union(Vec<TypeRefId>),
    Intersection(Vec<TypeRefId>),
    Function {
        params: Vec<TypeParam>,
        /// The declared parameter names, parallel to `params`; an empty entry
        /// is a binding this reader could not name (a destructuring pattern).
        /// Presentation only: the interned type keeps its own shape.
        param_names: Vec<Box<str>>,
        ret: TypeRefId,
    },
    Literal(Lit),
    Object {
        props: Vec<(Option<Box<str>>, TypeRefId, bool)>,
        /// The literal writes a **call** signature (`{ (): void }`). This stage
        /// does not lower one, so the type cannot be proven to lack a call
        /// signature and [`crate::analysis::infer`] answers the recovery
        /// sentinel instead of an object type the callability verdict would read
        /// as "no call signature".
        call_signature: bool,
        /// The literal writes a **construct** signature (`{ new (): Date }`),
        /// with the same fail-closed consequence.
        construct_signature: bool,
        /// Its **index** signatures (`{ [k: string]: number }`), in source
        /// order. Lowered because the reference spells them in a
        /// `has no call/construct signatures` elaboration; a signature whose
        /// key or value this stage cannot lower sets
        /// [`Self::unmodeled_index_signature`] instead.
        index_signatures: Vec<IndexSignatureRef>,
        /// At least one index signature was not lowered. The whole literal then
        /// keeps the recovery sentinel, so no message has to spell a member the
        /// reader could not see.
        unmodeled_index_signature: bool,
        /// A member whose **spelling** this stage cannot reproduce: a method or
        /// accessor signature (`m(): void`, which the reference prints with its
        /// parameter list while this stage would render a function-typed
        /// property) and a `readonly` property (`{ readonly a: number; }`, whose
        /// modifier is not carried). The literal fails closed instead of
        /// publishing a message the reference would not print.
        unmodeled_member: bool,
    },
    Unknown,
}

/// The call/construct signature members one declaration writes.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(crate) struct TypeSignatures {
    pub(crate) call: bool,
    pub(crate) construct: bool,
}

/// One index-signature member of a type literal, lowered for the interned type.
#[derive(Debug, Clone, PartialEq)]
pub struct IndexSignatureRef {
    /// The parameter name the source wrote (`k` in `[k: string]`). It is part of
    /// the rendered source type, not of the relation.
    pub name: Box<str>,
    /// The key type (`string`, `number`, …).
    pub key: TypeRefId,
    /// The type every read through the signature answers.
    pub value: TypeRefId,
    /// The signature was written `readonly`, which the reference prints.
    pub readonly: bool,
}

/// The per-def body arenas.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Body {
    pub params: Vec<Param>,
    /// Whether the declaration wrote the generator marker (`function*`). A
    /// generator's effective return type is its `Generator`/`AsyncGenerator`,
    /// not its annotation, so the missing-return family reads this to keep a
    /// `never` annotation from being treated as the callable's end type (issue
    ///  review).
    pub is_generator: bool,
    /// The body's own declared type parameters (`function f<T>(…)`). A
    /// declarator body keeps them empty: its callable's type parameters live
    /// on the initializer's [`Callable`].
    pub type_params: Vec<TypeParamDecl>,
    /// Annotated return type (function bodies only).
    pub ret: Option<TypeRefId>,
    /// The declarator's own annotation/initializer data (declarator bodies
    /// only).
    pub declarator: Option<Declarator>,
    pub root_expr: Option<ExprId>,
    pub exprs: Vec<Expr>,
    pub patterns: Vec<Pat>,
    pub type_refs: Vec<TypeRef>,
}

/// HIR ID ↔ range source map: one exact range per arena entry, computed
/// with a running cursor over the lossless tree.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BodySourceMap {
    expr_ranges: Vec<TextRange>,
    pat_ranges: Vec<TextRange>,
    type_ref_ranges: Vec<TextRange>,
}

impl BodySourceMap {
    pub fn expr_range(&self, id: ExprId) -> Option<TextRange> {
        self.expr_ranges.get(id.index()).copied()
    }

    pub fn pat_range(&self, id: PatId) -> Option<TextRange> {
        self.pat_ranges.get(id.index()).copied()
    }

    pub fn type_ref_range(&self, id: TypeRefId) -> Option<TextRange> {
        self.type_ref_ranges.get(id.index()).copied()
    }

    pub fn expr_ranges(&self) -> &[TextRange] {
        &self.expr_ranges
    }

    pub fn pat_ranges(&self) -> &[TextRange] {
        &self.pat_ranges
    }

    /// Every range shifted by `delta` bytes, or `None` when a shifted position
    /// leaves the `u32` coordinate space.
    ///
    /// This is the range half of per-owner HIR reuse: when a
    /// body's literal text is byte-identical across generations, its lowered
    /// arena is the same arena and only the body's start position moved; every
    /// range that names a source position therefore moves by that one delta.
    /// The [`error_expr`](BodyLower::error_expr) sentinel
    /// ([`TextRange::empty(0)`](TextRange)) names **no** source position and is
    /// preserved — a cold lowering would record the same zero again, so moving
    /// it would make the incremental map differ from the oracle. A failure (a
    /// negative position, which the identity proof cannot produce) is the
    /// caller's fail-closed signal, never clamped.
    fn shifted(&self, delta: i64) -> Option<BodySourceMap> {
        Some(BodySourceMap {
            expr_ranges: shift_ranges(&self.expr_ranges, delta)?,
            pat_ranges: shift_ranges(&self.pat_ranges, delta)?,
            type_ref_ranges: shift_ranges(&self.type_ref_ranges, delta)?,
        })
    }
}

/// Whether `range` is the "no source position" sentinel a lowered
/// [`Expr::Error`] carries.
///
/// [`BodyLower::error_expr`] records [`TextRange::empty(0)`](TextRange), and the
/// depth-budget truncation reaches it (`MAX_LOWER_DEPTH`). A real source range
/// inside a top-level or class-member body cannot be empty at offset zero: the
/// body starts after its declaration header, so the sentinel is unambiguous.
///
/// The inference memo's range rebase reads this same predicate so the two
/// copies of "no source position" cannot drift.
pub(crate) fn is_no_source_range(range: TextRange) -> bool {
    u32::from(range.start()) == 0 && u32::from(range.end()) == 0
}

/// Shift one position by `delta` bytes, `None` when the result is not a valid
/// non-negative offset.
fn shift_position(position: TextPosition, delta: i64) -> Option<TextPosition> {
    let shifted = i64::from(u32::from(position)) + delta;
    u32::try_from(shifted).ok().map(TextPosition::new)
}

/// [`shift_position`] over a range's two ends, preserving the
/// [`is_no_source_range`] sentinel.
fn shift_range(range: TextRange, delta: i64) -> Option<TextRange> {
    if is_no_source_range(range) {
        return Some(range);
    }
    Some(TextRange::new(
        shift_position(range.start(), delta)?,
        shift_position(range.end(), delta)?,
    ))
}

fn shift_ranges(ranges: &[TextRange], delta: i64) -> Option<Vec<TextRange>> {
    ranges
        .iter()
        .copied()
        .map(|range| shift_range(range, delta))
        .collect()
}

/// The owner key of one lowered body: the declaration whose body this is.
///
/// The ItemTree numbers its own declarations `0..n`, so a `LocalId` alone
/// cannot key a body that no ItemTree entry owns. [`BodyOwner`] is the one
/// spelling of "whose body is this" and every consumer ([`BodyMap`]'s owner
/// index, inference's per-query memo and cycle guard) reads it here instead of
/// inventing a second identity scheme.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BodyOwner {
    /// The body of the top-level declaration `id` — a function body, a
    /// declarator initializer.
    Declaration(LocalId),
    /// The `member`-th callable member body of the class declaration `class`
    /// The class is a top-level declaration and owns a
    /// [`LocalId`]; a member of it owns none, and its **position** is the
    /// only identity it has, because every bodyless overload signature of a
    /// group shares one name.
    ClassMember { class: LocalId, member: u32 },
    /// The synthetic module body (P4.4c).
    Module,
}

impl BodyOwner {
    /// The declaration whose body this is, when the ItemTree owns one.
    ///
    /// `None` for the module body (no declaration owns it) and for a class
    /// member body (the class owns the *body list*, not the member).
    pub const fn declaration(self) -> Option<LocalId> {
        match self {
            BodyOwner::Declaration(id) => Some(id),
            BodyOwner::ClassMember { .. } | BodyOwner::Module => None,
        }
    }

    /// The class declaration a member body belongs to, when the body is one.
    pub const fn enclosing_class(self) -> Option<LocalId> {
        match self {
            BodyOwner::ClassMember { class, .. } => Some(class),
            BodyOwner::Declaration(_) | BodyOwner::Module => None,
        }
    }
}

/// One top-level def with its lowered body.
#[derive(Debug, Clone, PartialEq)]
pub struct DefWithBody {
    /// What owns the body (`Scope.owner`, task N3 — the `DefWithBodyId`
    /// precursor bodies are keyed on).
    pub owner: BodyOwner,
    pub body: Body,
    pub source_map: BodySourceMap,
    /// The source span this body was lowered from — the whole top-level
    /// declaration node, the class member node, or the declarator node.
    ///
    /// It is the **reuse proof** of per-owner HIR reuse: a later
    /// generation may clone this body only when the text at this span is
    /// byte-identical to the new generation's corresponding span, and then
    /// every source range it carries is shifted by the span's positional delta
    /// (the [`Expr::Error`] no-source sentinel excepted). The module body has
    /// no single owning node, so it records the whole file.
    ///
    /// The type pipeline never reads it. [`BodyMap`] equality compares it like
    /// every other field, so two maps lowered from the same text compare equal
    /// regardless of how they were produced.
    pub span: TextRange,
}

impl DefWithBody {
    /// The class declaration whose member body this is, when it is one
    /// ([`BodyOwner::enclosing_class`]).
    pub fn enclosing_class(&self) -> Option<LocalId> {
        self.owner.enclosing_class()
    }
}

/// One nested `type X = …` declaration a body writes: the name it binds and
/// the **statement scope** it binds it in — the innermost enclosing block at
/// the declaration.
///
/// `scope: None` means the lowering had no provable statement block — a
/// recovered switch body with a `{` but no matching `}` (the reachable shape; a
/// switch with no brace at all has no case list), or an alias lowered outside
/// any block. [`BodyMap::shadows_alias`] then answers for the enclosing block
/// (the whole def when the reading def is the module), the fail-closed reading.
/// A module top-level `TypeAliasDeclaration` never reaches this record: it is a
/// registered alias for the file, not a shadow.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ShadowedAlias {
    name: Box<str>,
    scope: Option<TextRange>,
}

/// All of one file's top-level bodies plus the module tables inference
/// resolves names against.
///
/// Equality deliberately ignores [`BodyMap::module_frame_cell`]: that cell is
/// a **cache of a derivation** of the fields compared below, filled on the
/// first inference that asks for it. Two maps with the same source have the
/// same module frame whether or not either has been asked to build it, so a
/// cache state must not make semantically equal maps compare unequal.
#[derive(Debug, Clone, Default)]
pub struct BodyMap {
    defs: Vec<DefWithBody>,
    owner_index: HashMap<BodyOwner, usize>,
    /// Constructor **signatures** per class declaration, in source order
    ///
    /// Each entry is a lowered [`TypeRef::Function`] over the constructor's
    /// declared parameters, living in the module body's type-ref arena like the
    /// property annotations of. The record exists because a `new` site's
    /// arguments have to be related to the constructor's declared parameters,
    /// and the class owns no def of its own: a constructor body carries no
    /// statements more often than not (`constructor(x: number) {}`), so the
    /// body-lowering path cannot be the source. The key is the class
    /// declaration's **name** (unique in a file), the same key
    /// [`BodyMap::type_member_ref`] uses.
    class_constructors: HashMap<Box<str>, ClassConstructors>,
    /// Bodyless **method** signatures per class declaration and method name
    ///
    /// The checker's inference entry has no nominal environment, so a class
    /// method group is only reachable through this file's own declarations —
    /// the same reason [`BodyMap::class_constructors`] exists. The record is
    /// what lets a member call (`c.m(true)`) run the one shared overload
    /// selection and answer the reference's TS 2769 family when no candidate
    /// wins. A method that declares no bodyless signature has no entry, which
    /// keeps the pre-existing silence of implementation-only methods.
    class_methods: HashMap<Box<str>, ClassMethods>,
    /// The **first heritage base** each class declaration of this file names
    /// (`class Derived extends Base {}` → `Derived` → `Base`), when the base is
    /// a plain identifier.
    ///
    /// A derived class with no constructor of its own inherits the base's
    /// constructor signature, so the `new` relation has to follow this edge.
    ///
    /// A **plain identifier** base is recorded, with or without a type-argument
    /// list (`extends Base`, `extends Base<T>`); the arguments themselves are
    /// not instantiated, so a constructor parameter that depends on one resolves
    /// to unknown and the relation fails closed. A **qualified** base
    /// (`extends A.B`, `extends A['B']`), an expression base, or a base whose
    /// shape this reader does not recognise is [`Heritage::Unresolved`], and the
    /// relation then fails closed rather than following a same-named local
    /// declaration.
    class_heritage: HashMap<Box<str>, Heritage>,
    /// The **declared type parameters** of each class declaration of this file,
    /// in source order (`class Box<T extends V> {}` → `Box` → `[T]`), lowered
    /// into the module body's type-ref arena exactly like the constructor
    /// signatures beside it.
    ///
    /// The record exists for the same reason [`BodyMap::class_constructors`]
    /// does: a class owns no def of its own, so the body-lowering path cannot
    /// be the source, and a `new` site's type-argument list (TS 2558) and the
    /// constructor parameters it instantiates both need the
    /// declaration's own parameter list. A class with no type-parameter list is
    /// recorded as an **empty** list — "visited, non-generic" — so
    /// `new A<number>(…)` over it can report `Expected 0 type arguments`; a
    /// class no lowering visit reached is absent, which stays fail-closed.
    class_type_params: HashMap<Box<str>, Vec<TypeParamDecl>>,
    /// The signature members each **interface** declaration of this file writes
    /// (`interface F { (x: number): void }` → `F` → `call`).
    ///
    /// A call or `new` site whose callee is annotated with an interface needs
    /// this fact to answer what the interface *is*: with a call signature it is
    /// callable (the reference stays silent), without one it is the 2349/2351
    /// family. Absent means the declaration was not visited, which
    /// stays fail-closed.
    type_signatures: HashMap<Box<str>, TypeSignatures>,
    /// The synthetic module body (P4.4c): the file's top-level statements no
    /// declaration owns, in source order, as one [`Expr::Block`] root. It is
    /// keyed by [`BodyOwner::Module`] and kept out of `defs` so the
    /// ItemTree-owned def table — and everything derived from it — is
    /// untouched; [`BodyMap::def_at`] and [`BodyMap::def_count`] extend that
    /// table with it for inference and the checker.
    module: Option<DefWithBody>,
    /// The file's lowering, **handed in rather than computed here**
    /// ([`LoweredFile`]): the body lowering is a reader of the file's
    /// `ItemTree`/`DefMap`, never a second producer of them.
    ///
    /// Both are shared `Arc`s, so the very tables a module load holds for this
    /// file are the ones this map reads — that is what makes a request that
    /// loads a file and then checks it lower the file **once**
    /// (`R2-QUERY-KEY-VALUE-UNIFIED`). The snapshot-driven entries take them
    /// from [`AnalysisSnapshot::lowering_of`], which memoizes the pair per
    /// parse; the snapshot-less entry ([`BodyMap::lower`]) takes the pair from
    /// [`LoweredFile::lower`], the crate's one lowering site.
    ///
    /// [`AnalysisSnapshot::lowering_of`]:
    ///     crate::analysis::snapshot::AnalysisSnapshot::lowering_of
    tree: Arc<ItemTree>,
    def_map: Arc<DefMap>,
    /// The module-level `type X = …` aliases this file declares, by name,
    /// lowered into the **module body's** type-ref arena (so the ids index
    /// `module_def().body.type_refs`). A generic alias (`type Box<T> = …`) is
    /// deliberately absent: instantiating one needs a type-argument mapping
    /// this stage does not build, so its name keeps the fail-closed
    /// [`TypeRef::Name`] reading. A nested `type` declaration is absent too —
    /// it is scoped to the body that writes it, and a name it may shadow is
    /// recorded in `shadowed_alias_names` instead.
    alias_type_refs: HashMap<Box<str>, TypeRefId>,
    /// The names a **nested** `type X = …` declaration binds, **per def**:
    /// entry `index` belongs to def `index` ([`BodyMap::def_at`]), with the
    /// module body last. Each entry also records the **statement scope** (the
    /// enclosing block's range) that wrote the declaration, because a nested
    /// `type` binds only its own block: a `type U` in a nested function's body
    /// or in a sibling block must not close a module alias read elsewhere in
    /// the same def. The def-level split already kept unrelated
    /// bodies apart; the scope is what keeps unrelated *blocks* inside one
    /// def apart. [`BodyMap::shadows_alias`] answers with the use site's range;
    /// `None` there (the member-surface readers, whose use site has no single
    /// offset) keeps the deliberately coarse enclosing-block answer (the whole
    /// def when the reading def is the module).
    shadowed_alias_names: Vec<Vec<ShadowedAlias>>,
    /// The declared type of every property member of the interface and class
    /// declarations **this file writes**, by type name and then member name.
    ///
    /// The annotation is lowered **once**, during the same top-level walk that
    /// lowers the file's bodies, into the module body's type-ref arena
    /// ([`BodyMap::module_def`]) — so the checker's member read and the
    /// editor's member read resolve one property through the same fact instead
    /// of each re-reading the source.
    ///
    /// Deliberately absent, each fail-closed (`None` means "not known", never
    /// "absent"): a member with no annotation, an index/call/construct
    /// signature, a member reached only through `extends`/`implements`
    /// heritage, a computed or otherwise unreadable name, and a declaration the
    /// ItemTree does not name.
    type_member_refs: HashMap<Box<str>, HashMap<Box<str>, TypeMemberRef>>,
    /// Declared type names whose own or merged member surface writes an index
    /// signature. An index signature cannot make an object literal correspond
    /// to an explicitly declared class or interface under the ArkTS
    /// restriction, so the untyped-literal rule records the negative fact here.
    type_index_signatures: HashSet<Box<str>>,
    /// The module frame, built at most once per map.
    ///
    /// The frame is a pure function of [`BodyMap::tree`] and
    /// [`BodyMap::def_index_of`], and this map is immutable — every edit
    /// produces a new `BodyMap` — so caching it here expires with the map
    /// version by construction. It is deliberately **not** a global or a
    /// static: a shared cell would let a later `BodyMap` read an earlier one's
    /// frame. Interior mutability is the [`OnceLock`]; the value is shared as
    /// an `Arc` so a cloned map reuses it instead of copying the binding table.
    ///
    /// The cell is analysis-internal: the frame type and the build live in
    /// [`crate::analysis::infer`], which reads it through
    /// [`BodyMap::module_frame_cell`]. No other module can see it, so it adds
    /// no public surface.
    module_frame_cell: OnceLock<Arc<Frame>>,
}

impl PartialEq for BodyMap {
    fn eq(&self, other: &BodyMap) -> bool {
        self.defs == other.defs
            && self.owner_index == other.owner_index
            && self.module == other.module
            && self.tree == other.tree
            && self.def_map == other.def_map
            && self.alias_type_refs == other.alias_type_refs
            && self.shadowed_alias_names == other.shadowed_alias_names
            && self.type_member_refs == other.type_member_refs
            && self.type_index_signatures == other.type_index_signatures
            && self.class_constructors == other.class_constructors
            && self.class_methods == other.class_methods
            && self.class_heritage == other.class_heritage
            && self.class_type_params == other.class_type_params
    }
}

/// One property member's declared type, as this file's own lowering read it:
/// the annotation's [`TypeRefId`] in the **module** body's arena, plus the
/// head's `?` marker.
///
/// The CST-side sibling is [`Member`](crate::analysis::type_body::Member),
/// which measures the same head; this is that head lowered for inference.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TypeMemberRef {
    /// The member annotation, lowered into the module body's type-ref arena.
    pub type_ref: TypeRefId,
    /// The head carried a `?` marker, so a read of the member includes
    /// `undefined` — the declared-type reading under `strictNullChecks`
    /// without `exactOptionalPropertyTypes`, the configuration the pinned
    /// oracle compiler was probed with.
    pub optional: bool,
}

/// One declared member signature of a class: the lowered function type and the
/// parameter **names** the declaration wrote, in source order.
///
/// The names are presentation data, not type identity: the type core erases
/// them, but the reference's TS 2769 message spells a candidate's signature
/// (`(x: number, y?: string): void`) with the declared names, so a declaration
/// surface this stage must reproduce byte for byte has to keep them.
/// `parameters.len()` and [`TypeRef::Function`]'s parameter list are parallel;
/// a slot whose binding this reader could not name (a destructuring pattern)
/// contributes an empty name, which suppresses the message instead of printing
/// an invented one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DeclaredSignatureRef {
    /// The member's signature, lowered into the module body's type-ref arena.
    pub(crate) signature: TypeRefId,
    /// Each declared parameter's name, in source order.
    pub(crate) parameters: Vec<Box<str>>,
}

/// One class declaration's constructor signatures,
/// split the way the reference's overload set is: the **bodyless**
/// declarations are the public overload group and an implementation is never a
/// candidate ([`crate::analysis::infer`]'s `constructor_overload_group` makes
/// the same split for the nominal route). A class with a single implementation
/// and no signature is a group of one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ClassConstructors {
    /// `constructor(x: number): void;` signatures, in source order.
    pub(crate) signatures: Vec<DeclaredSignatureRef>,
    /// The implementation's signature (`constructor(x: number) { … }`), in
    /// source order (at most one).
    pub(crate) implementations: Vec<DeclaredSignatureRef>,
}

/// One class declaration's **bodyless method** signatures, keyed by the method
/// name.
///
/// Only overload *signatures* are recorded: a method with a body and no
/// bodyless declaration is not an overload group, and this file's checker
/// inference entry keeps answering nothing for it (the pre-existing boundary).
/// A method that writes signatures beside its implementation records the
/// signatures only, exactly like [`ClassConstructors`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ClassMethods {
    /// `m(x: number): void;` signatures per method name, in source order.
    pub(crate) signatures: HashMap<Box<str>, Vec<DeclaredSignatureRef>>,
}

impl BodyMap {
    /// The heritage clause the class declaration `class` names, when a lowering
    /// visit reached it. `None` means the class was not visited, which is not
    /// the same statement as [`Heritage::None`] (a visited class with no
    /// `extends`).
    pub(crate) fn class_heritage(&self, class: &str) -> Option<&Heritage> {
        self.class_heritage.get(class)
    }

    /// The constructor signatures of the class declaration `class`, in source
    /// order, when a lowering visit reached it (`None` for a declaration no
    /// pass visited; an **empty** group means the class declares no
    /// constructor signature, so the language's implicit zero-argument
    /// constructor is the caller's answer).
    pub(crate) fn class_constructors(&self, class: &str) -> Option<&ClassConstructors> {
        self.class_constructors.get(class)
    }

    /// The signature members the **interface** declaration `name` writes, when
    /// a lowering visit reached it (`Some` with both flags false is a visited
    /// interface that writes neither, which is a reportable shape).
    pub(crate) fn type_signatures(&self, name: &str) -> Option<TypeSignatures> {
        self.type_signatures.get(name).copied()
    }

    /// The bodyless method signatures of the class declaration `class`, when a
    /// lowering visit reached it. `None` means the declaration was not visited;
    /// an entry without the method means the class declares no bodyless
    /// signature for it (an implementation-only method, which keeps the
    /// pre-existing single-signature silence).
    pub(crate) fn class_methods(&self, class: &str) -> Option<&ClassMethods> {
        self.class_methods.get(class)
    }

    /// The declared type parameters of the class declaration `class`, in source
    /// order, when a lowering visit reached it. `None` means the declaration
    /// was not visited (a nested class no pass reached), which is not the same
    /// statement as an **empty** list (a visited, non-generic class); callers
    /// may only report a type-argument count or constraint from `Some`, exactly
    /// like [`BodyMap::class_constructors`].
    pub(crate) fn class_type_params(&self, class: &str) -> Option<&[TypeParamDecl]> {
        self.class_type_params.get(class).map(Vec::as_slice)
    }

    /// The cell holding this map's module frame.
    ///
    /// Analysis-internal: [`crate::analysis::infer`] owns the frame's build and
    /// is the only reader. It is one `OnceLock` per `BodyMap`, so it expires
    /// with the map exactly when the lowering does.
    pub(super) fn module_frame_cell(&self) -> &OnceLock<Arc<Frame>> {
        &self.module_frame_cell
    }

    /// Lower every top-level function body and declarator initializer of
    /// the parsed file, plus the module body over the statements none of them
    /// owns.
    ///
    /// The **snapshot-less** entry: it has no memo to ask, so it lowers the
    /// parse's `ItemTree`/`DefMap` through [`LoweredFile::lower`] — the crate's
    /// one lowering site — and hands that pair to
    /// [`lower_from`](Self::lower_from). It counts nothing; the counted,
    /// snapshot-driven form is [`lower_counted_from`](Self::lower_counted_from).
    pub fn lower(parsed: &ParseOutput) -> BodyMap {
        let lowered = LoweredFile::lower(parsed);
        BodyMap::lower_inner(parsed, &lowered, None)
    }

    /// [`lower`](Self::lower) over the **shared** lowering of `parsed`: the
    /// file's `ItemTree`/`DefMap` pair the caller already holds, so this map
    /// never lowers them itself.
    ///
    /// `lowered` must be the lowering of exactly `parsed` — a pair lowered from
    /// a different parse would key this map's bodies to another tree. The
    /// snapshot-driven form keeps that true by construction: it takes the pair
    /// from [`AnalysisSnapshot::lowering_of`](crate::analysis::snapshot::AnalysisSnapshot::lowering_of),
    /// whose key **is** the parse.
    pub fn lower_from(parsed: &ParseOutput, lowered: &LoweredFile) -> BodyMap {
        BodyMap::lower_inner(parsed, lowered, None)
    }

    /// The callable bodies and field initializers of `parsed`'s **struct**
    /// declarations, lowered into a map of their own.
    ///
    /// The shared file map deliberately owns no struct member body: the type
    /// stage, inference and applicability consume that map, and adding bodies
    /// there would silently widen their inputs. One consumer needs them — the
    /// SDK-exception stage, whose sites live in component methods — so it asks
    /// for this scoped map and walks the two together. The scoped map reuses
    /// the caller's shared `ItemTree`/`DefMap`, exactly like
    /// [`lower_from`](Self::lower_from), and carries no module body: it holds
    /// only member bodies keyed by their `BodyOwner`.
    pub fn lower_struct_members(parsed: &ParseOutput, lowered: &LoweredFile) -> BodyMap {
        let mut map = BodyMap {
            tree: lowered.tree().clone(),
            def_map: lowered.def_map().clone(),
            ..BodyMap::default()
        };
        let mut offset = TextPosition::default();
        for child in parsed.green.children() {
            let start = offset;
            offset += child.text_len();
            let GreenElement::Node(node) = child else {
                continue;
            };
            if node.kind() != SyntaxKind::StructDeclaration {
                continue;
            }
            lower_class_members(&node, TextRange::new(start, offset), &mut map, None, true);
        }
        map
    }

    /// [`lower_from`](Self::lower_from) as one counted execution of
    /// [`QueryKind::Body`]: the snapshot-driven paths reach this form through
    /// the host-owned body cache's builder
    /// ([`AnalysisSnapshot::body_map_of`](crate::analysis::snapshot::AnalysisSnapshot::body_map_of),
    /// so a cache hit records a hit and only the builder records the
    /// execution.
    ///
    /// The `ItemTree` and `DefMap` this map reads are **not** counted here:
    /// they were computed and counted once by
    /// [`AnalysisSnapshot::lowering_of`](crate::analysis::snapshot::AnalysisSnapshot::lowering_of),
    /// which owns their key. `Body` therefore counts the body walk alone and
    /// can never hide the lowerings behind it. Recording cannot change the map
    /// (see [`crate::analysis::query`]).
    pub fn lower_counted_from(
        parsed: &ParseOutput,
        lowered: &LoweredFile,
        counters: &QueryCounters,
    ) -> BodyMap {
        BodyMap::lower_inner(parsed, lowered, Some(counters))
    }

    /// [`lower_counted_from`](Self::lower_counted_from) with a per-owner reuse
    /// source: when `reuse` names a body map of an earlier
    /// generation of the same file, every top-level declaration body, class
    /// member body and declarator initializer whose source text is
    /// byte-identical is cloned from that map and rebased to this generation's
    /// positions; only the bodies that changed are lowered here.
    ///
    /// The reuse proof is the text itself: the previous body's
    /// [`DefWithBody::span`](DefWithBody) and this generation's corresponding
    /// span are compared byte for byte against the two generations' text, and
    /// the HIR is cloned only when they are equal. Anything the proof cannot
    /// establish — a changed top-level item structure, a recovery parse, a
    /// span outside either text, a rebase that would leave the coordinate
    /// space — fails closed to a whole-file rebuild (the returned
    /// [`OwnerHirReport::fallback`] records it). The result is always the map a
    /// cold [`lower`](Self::lower) of the same parse produces; the report only
    /// says how much work the reuse saved.
    pub fn lower_counted_reusing(
        parsed: &ParseOutput,
        lowered: &LoweredFile,
        counters: &QueryCounters,
        reuse: Option<BodyReuse<'_>>,
    ) -> (BodyMap, OwnerHirReport) {
        counters.record_execution(QueryKind::Body);
        match reuse {
            Some(reuse) => match BodyMap::lower_incremental(parsed, lowered, &reuse) {
                Some(result) => result,
                None => (
                    BodyMap::lower_file(parsed, lowered, None),
                    OwnerHirReport {
                        considered: true,
                        owners: reuse.previous.defs.len(),
                        rebuilt: reuse.previous.defs.len(),
                        fallback: true,
                        ..OwnerHirReport::default()
                    },
                ),
            },
            None => (
                BodyMap::lower_file(parsed, lowered, None),
                OwnerHirReport::default(),
            ),
        }
    }

    fn lower_inner(
        parsed: &ParseOutput,
        lowered: &LoweredFile,
        counters: Option<&QueryCounters>,
    ) -> BodyMap {
        if let Some(counters) = counters {
            counters.record_execution(QueryKind::Body);
        }
        BodyMap::lower_file(parsed, lowered, None)
    }

    /// The one file-lowering walk. `reuse` is the incremental decision point:
    /// every def it produces either comes from `reuse` (a rebased clone of the
    /// previous generation's HIR) or from the fresh lowering closure at the
    /// same site, so the walk's order — and therefore every id and index — is
    /// identical either way.
    fn lower_file(
        parsed: &ParseOutput,
        lowered: &LoweredFile,
        mut reuse: Option<&mut OwnerReuse<'_>>,
    ) -> BodyMap {
        let mut map = BodyMap {
            tree: lowered.tree().clone(),
            def_map: lowered.def_map().clone(),
            ..BodyMap::default()
        };
        let mut offset = TextPosition::default();
        let mut module = BodyLower::default();
        let mut statements = Vec::new();
        for child in parsed.green.children() {
            let start = offset;
            offset += child.text_len();
            if let GreenElement::Node(node) = child {
                let range = TextRange::new(start, offset);
                lower_top_node(&node, range, &mut module, &mut map, reuse.as_deref_mut());
                if is_module_body_statement(node.kind()) {
                    statements.push(module.lower_statement(&node, start));
                }
            }
        }
        let root = module.expr(TextRange::empty(0u32.into()), Expr::Block(statements));
        let body = module.finish_body(Vec::new(), Some(root));
        let (source_map, shadowed) = module.finish();
        // The module body is the last extended def, so its shadow set is the
        // last entry ([`BodyMap::def_at`]).
        map.shadowed_alias_names.push(shadowed);
        // The module body owns no single node: its span is the file, so a
        // later generation's identity proof cannot reuse it (it is rebuilt on
        // every generation, which is also what keeps the module arena's ids
        // valid for the class/alias/member tables lowered into it).
        map.module = Some(DefWithBody {
            owner: BodyOwner::Module,
            body,
            source_map,
            span: TextRange::new(TextPosition::default(), offset),
        });
        debug_assert_eq!(
            map.shadowed_alias_names.len(),
            map.defs.len() + 1,
            "the shadow table is indexed like `BodyMap::def_at`, module body last"
        );
        map
    }

    /// The per-owner incremental build: `Some` exactly when every precondition
    /// held and the walk completed over the previous map's def count; `None`
    /// is the fail-closed answer the caller turns into a whole-file rebuild.
    fn lower_incremental(
        parsed: &ParseOutput,
        lowered: &LoweredFile,
        reuse: &BodyReuse<'_>,
    ) -> Option<(BodyMap, OwnerHirReport)> {
        // A recovery generation has no reliable item boundary; refuse to build
        // a per-owner proof on it (`修复错误` therefore rebuilds the whole file).
        if !parsed.errors.is_empty() {
            return None;
        }
        if !same_item_structure(reuse.previous.tree(), lowered.tree()) {
            return None;
        }
        let mut owners = OwnerReuse {
            previous: reuse.previous,
            previous_text: reuse.previous_text,
            current_text: reuse.current_text,
            cursor: 0,
            reused: 0,
            rebuilt: 0,
            failed: false,
        };
        let map = BodyMap::lower_file(parsed, lowered, Some(&mut owners));
        if owners.failed || owners.cursor != reuse.previous.defs.len() {
            return None;
        }
        Some((
            map,
            OwnerHirReport {
                considered: true,
                owners: owners.cursor,
                reused: owners.reused,
                rebuilt: owners.rebuilt,
                fallback: false,
            },
        ))
    }

    /// The synthetic module body, when the file lowered one (always, in
    /// practice: [`BodyMap::lower`] builds it even for an empty statement
    /// list, so the availability of the slot never depends on the file's
    /// content).
    pub fn module_def(&self) -> Option<&DefWithBody> {
        self.module.as_ref()
    }

    /// Accounted heap bytes of this map's own payload, for the host-owned
    /// body cache's byte budget.
    ///
    /// The walk covers the defs and their arenas, the module body, the
    /// owner/alias/member tables and the shadow scopes, plus the documented
    /// allocator margin. It deliberately does **not** walk the [`ItemTree`] or
    /// [`DefMap`] this map reads (`tree`/`def_map`): those are shared `Arc`s
    /// whose bytes the semantic cache already charges as its lowering shell and
    /// the parse it pins. The module frame is a derivation cached on the map
    /// after inference; it is not charged here, so this reading is a floor for
    /// a map whose frame has been built (the frame is rebuilt from the tree and
    /// carries no text).
    pub(crate) fn accounted_bytes(&self) -> usize {
        let mut bytes = std::mem::size_of::<BodyMap>()
            + allocation(self.defs.capacity() * std::mem::size_of::<DefWithBody>())
            + allocation(
                self.owner_index.capacity()
                    * (std::mem::size_of::<BodyOwner>() + std::mem::size_of::<usize>()),
            );
        for def in &self.defs {
            bytes += def_with_body_bytes(def);
        }
        if let Some(module) = &self.module {
            bytes += def_with_body_bytes(module);
        }
        for (name, constructors) in &self.class_constructors {
            bytes += allocation(name.len())
                + declared_signatures_bytes(&constructors.signatures)
                + declared_signatures_bytes(&constructors.implementations);
        }
        for (name, methods) in &self.class_methods {
            bytes += allocation(name.len())
                + allocation(
                    methods.signatures.capacity()
                        * (std::mem::size_of::<Box<str>>()
                            + std::mem::size_of::<Vec<DeclaredSignatureRef>>()),
                );
            for (method, signatures) in &methods.signatures {
                bytes += allocation(method.len()) + declared_signatures_bytes(signatures);
            }
        }
        for (name, heritage) in &self.class_heritage {
            bytes += allocation(name.len());
            if let Heritage::Named(base) = heritage {
                bytes += allocation(base.len());
            }
        }
        for name in self.alias_type_refs.keys() {
            bytes += allocation(name.len());
        }
        for shadows in &self.shadowed_alias_names {
            bytes += allocation(shadows.capacity() * std::mem::size_of::<ShadowedAlias>());
            for shadow in shadows {
                bytes += allocation(shadow.name.len());
            }
        }
        for (name, members) in &self.type_member_refs {
            bytes += allocation(name.len())
                + allocation(
                    members.capacity()
                        * (std::mem::size_of::<Box<str>>() + std::mem::size_of::<TypeMemberRef>()),
                );
            for member in members.keys() {
                bytes += allocation(member.len());
            }
        }
        for name in &self.type_index_signatures {
            bytes += allocation(name.len());
        }
        bytes + bytes / ACCOUNTING_MARGIN_DIVISOR
    }

    /// The defs in source order.
    pub fn defs(&self) -> &[DefWithBody] {
        &self.defs
    }

    /// The def at an *extended* index: [`BodyMap::defs`] first, the module
    /// body last. Inference and the checker iterate this index because the
    /// module body is checked like any other body even though no ItemTree
    /// entry owns it; the offset index deliberately keeps to `defs`.
    pub fn def_at(&self, index: usize) -> Option<&DefWithBody> {
        match self.defs.get(index) {
            Some(def) => Some(def),
            None if index == self.defs.len() => self.module.as_ref(),
            None => None,
        }
    }

    /// The number of indexable defs, the module body included.
    pub fn def_count(&self) -> usize {
        self.defs.len() + usize::from(self.module.is_some())
    }

    /// The source span of the def's **own body content**: its lowered root
    /// expression, or an empty span at the declaration when it has no
    /// expression at all (an annotated declarator without initializer).
    ///
    /// This is the per-def half of the inference memo's text key (
    /// slice 3): a later generation may answer for the def exactly when the
    /// text at this span is byte-identical and every semantic input outside it
    /// is unchanged ([`BodyMap::shell_digest`]). `None` is the fail-closed
    /// answer: a root that carries no source position (the recovery
    /// [`Expr::Error`] sentinel), a range that left its declaration, or an
    /// index with no def.
    ///
    pub fn def_body_span(&self, index: usize) -> Option<TextRange> {
        let def = self.defs.get(index)?;
        let Some(root) = def.body.root_expr else {
            return Some(TextRange::empty(def.span.start()));
        };
        let range = def.source_map.expr_range(root)?;
        if is_no_source_range(range) || !def.span.contains_range(range) {
            return None;
        }
        Some(range)
    }

    /// A deterministic digest of the text at the def's [`def_body_span`]
    /// (`None` when that span cannot be proven).
    ///
    /// Hashing the **whole** body text is deliberate: unlike the module
    /// surface digest it must move for every edit inside the body, because the
    /// answer's expression arena is this body's lowering.
    pub fn body_digest_at(&self, index: usize, text: &str) -> Option<u64> {
        let span = self.def_body_span(index)?;
        let start = usize::try_from(u32::from(span.start())).ok()?;
        let end = usize::try_from(u32::from(span.end())).ok()?;
        let slice = text.get(start..end)?;
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        hasher.write(slice.as_bytes());
        Some(hasher.finish())
    }

    /// The file's **body-excluded** text as one digest:
    /// the significant tokens outside the [`defs`](Self::defs) bodies, plus
    /// whether a line terminator separates consecutive tokens.
    ///
    /// This is the other half of the inference memo's own-file dependency.
    /// Every declaration the inference of one def can read — its header,
    /// imports/exports, class and interface member declarations, module-level
    /// aliases and statements — lives outside the lowered bodies, so an edit
    /// inside a *different* body leaves this digest and the def's own
    /// [`body_digest_at`](Self::body_digest_at) untouched while still moving
    /// every source position after it (the memo rebases by the body start).
    ///
    /// **Token-level, not byte-level**: spaces, tabs,
    /// blank lines and comments between tokens do not change a declaration, so
    /// they keep the digest; every token's own text — including whitespace
    /// inside string/template/regex literals and template raw parts — is hashed
    /// verbatim, so changing `"a  b"` to `"a b"` changes the digest. A line
    /// terminator between two tokens is hashed as one bit because it can change
    /// the parse (ASI) even when the token sequence is identical; adding a
    /// blank line to an already separated pair does not move it.
    ///
    /// The module body is deliberately not masked: it owns every top-level
    /// statement, and its own queries must therefore miss this shell whenever
    /// any of them changes.
    /// `None` — a body range outside its declaration, overlapping another body,
    /// a token split by a body boundary, a lexer error, or a recovery sentinel
    /// — is the fail-closed answer and the caller must recompute without
    /// retaining.
    pub fn shell_digest(&self, text: &str) -> Option<u64> {
        let mut bodies = Vec::with_capacity(self.defs.len());
        for def in &self.defs {
            let Some(root) = def.body.root_expr else {
                continue;
            };
            let range = def.source_map.expr_range(root)?;
            if is_no_source_range(range) || !def.span.contains_range(range) {
                return None;
            }
            bodies.push(range);
        }
        if bodies
            .windows(2)
            .any(|pair| pair[1].start() < pair[0].end())
        {
            return None;
        }
        let lexed = crate::syntax::lexer::lex(text);
        if !lexed.errors.is_empty() {
            return None;
        }
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        let mut body_index = 0usize;
        let mut previous_end: Option<TextPosition> = None;
        for token in &lexed.tokens {
            if token.kind == TokenKind::Eof {
                continue;
            }
            while body_index < bodies.len() && bodies[body_index].end() <= token.range.start() {
                body_index += 1;
            }
            if let Some(body) = bodies.get(body_index)
                && body.start() < token.range.end()
            {
                if body.contains_range(token.range) {
                    continue;
                }
                return None;
            }
            let start = usize::try_from(u32::from(token.range.start())).ok()?;
            let end = usize::try_from(u32::from(token.range.end())).ok()?;
            let token_text = text.get(start..end)?;
            if let Some(previous) = previous_end {
                let previous = usize::try_from(u32::from(previous)).ok()?;
                let gap = text.get(previous..start)?;
                let line_break = gap
                    .chars()
                    .any(|character| matches!(character, '\n' | '\r' | '\u{2028}' | '\u{2029}'));
                hasher.write_u8(u8::from(line_break));
            }
            hasher.write_u8(token.kind as u8);
            hasher.write(token_text.as_bytes());
            previous_end = Some(token.range.end());
        }
        Some(hasher.finish())
    }

    /// The def whose owner is `id` (the body key).
    pub fn def_for_owner(&self, id: LocalId) -> Option<&DefWithBody> {
        self.def_for(&BodyOwner::Declaration(id))
    }

    /// The def index whose owner is `id`.
    pub fn def_index_of(&self, id: LocalId) -> Option<usize> {
        self.def_index_for(&BodyOwner::Declaration(id))
    }

    /// The def `owner` keys, whichever of the three owner kinds it is.
    pub fn def_for(&self, owner: &BodyOwner) -> Option<&DefWithBody> {
        self.owner_index.get(owner).map(|&index| &self.defs[index])
    }

    /// The def index `owner` keys, or the module body's extended index.
    pub fn def_index_for(&self, owner: &BodyOwner) -> Option<usize> {
        match owner {
            BodyOwner::Module => self.module.as_ref().map(|_| self.defs.len()),
            _ => self.owner_index.get(owner).copied(),
        }
    }

    /// The ItemTree this map lowered from.
    pub fn tree(&self) -> &ItemTree {
        &self.tree
    }

    /// Whether a **nested** `type X = …` declaration in `def` binds `name`, so
    /// a module-level alias of that name must not be expanded at a use site in
    /// that def ( definite-assignment gate asks this before
    /// trusting an expanded reading, exactly like
    /// [`BodyMap::alias_type_ref`] does).
    ///
    /// `def` is an **extended** index ([`BodyMap::def_at`]): the module body
    /// answers for the file's top-level statements, a declaration body for its
    /// own annotations. The scope is the **def first**, then the statement
    /// block, not the file: a nested `type U` in an unrelated
    /// function must not close the module-level `U` read, and one in a nested
    /// function body or a sibling block must not close a read elsewhere in the
    /// *same* def. With a use-site `at`, only a declaration whose block
    /// contains it shadows; `None` asks the coarse enclosing-block question
    /// (the whole def at module level) and is the member-surface reading (its
    /// use sites have no single offset).
    ///
    /// Declaration order is deliberately not consulted: a `type` name is
    /// hoisted inside its block, so a declaration later in the same block does
    /// shadow an earlier use — the reference's own lexical rule.
    pub(crate) fn shadows_alias(&self, name: &str, def: usize, at: Option<TextPosition>) -> bool {
        let Some(shadows) = self.shadowed_alias_names.get(def) else {
            return false;
        };
        shadows.iter().any(|shadow| {
            shadow.name.as_ref() == name
                && match (at, shadow.scope) {
                    (None, _) | (Some(_), None) => true,
                    (Some(at), Some(scope)) => scope.contains(at),
                }
        })
    }

    /// The lowered right-hand side of the module-level `type` alias `name`,
    /// when this file declares one and the use site's def does not shadow it.
    ///
    /// The returned id indexes the **module body's** type-ref arena
    /// ([`BodyMap::module_def`]), never the caller's: an alias is declared once
    /// for the file, so its right-hand side is lowered once. `None` is the
    /// fail-closed answer — the name is not a module-level alias, the alias is
    /// generic, or a nested `type` declaration of the same name binds it **in
    /// `def`** ([`BodyMap::shadows_alias`]) — and the caller keeps the
    /// [`TypeRef::Name`] reading it would have used before.
    ///
    /// `def` is the extended def index of the **use site** being read, not the
    /// module body that stores the alias: the shadow question is lexical, and
    /// passing the def is what makes a nested declaration in an unrelated body
    /// stop closing the module alias. `at` is the reading
    /// annotation's position when the caller has one, so a nested declaration
    /// in a sibling block does not close it either; `None` asks the
    /// enclosing-block question (the whole def at module level) and is what the
    /// member-surface reader uses (it has no single use-site offset), the
    /// fail-closed direction.
    pub fn alias_type_ref(
        &self,
        name: &str,
        def: usize,
        at: Option<TextPosition>,
    ) -> Option<TypeRefId> {
        if self.shadows_alias(name, def, at) {
            return None;
        }
        self.alias_type_refs.get(name).copied()
    }

    /// The declared type of the property member `member` of the type `name`
    /// **this file declares**, when both are written here and the member wrote
    /// an annotation ([`lower_type_members_top`] records them).
    ///
    /// Fail-closed: every head the surface does not carry answers `None`, and a
    /// caller must read that as "this stage does not know" — never as "the
    /// member is absent". The member-existence verdict is
    /// [`crate::analysis::member_lookup`]'s alone.
    pub fn type_member_ref(&self, name: &str, member: &str) -> Option<TypeMemberRef> {
        self.type_member_refs.get(name)?.get(member).copied()
    }

    /// Whether the interface or class `name` declares at least one index
    /// signature in this file. Merged declarations accumulate this negative
    /// fact, and a name written only by an imported declaration is absent and
    /// therefore stays outside the local proof.
    pub fn type_has_index_signature(&self, name: &str) -> bool {
        self.type_index_signatures.contains(name)
    }

    /// The DefMap over the tree.
    pub fn def_map(&self) -> &DefMap {
        &self.def_map
    }

    /// The def containing `offset`, as its index into `defs`. The innermost
    /// (shortest) expression or pattern range containing the offset decides
    /// across disjoint defs.
    pub fn def_index_at_offset(&self, offset: TextPosition) -> Option<usize> {
        let mut best: Option<(usize, TextRange)> = None;
        for (index, def) in self.defs.iter().enumerate() {
            let Some(range) = def
                .source_map
                .expr_ranges
                .iter()
                .chain(def.source_map.pat_ranges.iter())
                .copied()
                .find(|range| range.contains(offset))
            else {
                continue;
            };
            let better = match best {
                None => true,
                Some((_, best_range)) => range.len() < best_range.len(),
            };
            if better {
                best = Some((index, range));
            }
        }
        best.map(|(index, _)| index)
    }

    fn push_def(
        &mut self,
        owner: BodyOwner,
        body: Body,
        source_map: BodySourceMap,
        shadowed: Vec<ShadowedAlias>,
        span: TextRange,
    ) {
        let index = self.defs.len();
        self.owner_index.insert(owner, index);
        self.defs.push(DefWithBody {
            owner,
            body,
            source_map,
            span,
        });
        self.shadowed_alias_names.push(shadowed);
    }
}

/// Accounted bytes of one def: its body arenas and source map.
fn def_with_body_bytes(def: &DefWithBody) -> usize {
    body_bytes(&def.body) + source_map_bytes(&def.source_map)
}

fn declared_signatures_bytes(signatures: &[DeclaredSignatureRef]) -> usize {
    allocation(std::mem::size_of_val(signatures))
        + signatures
            .iter()
            .map(|signature| {
                allocation(signature.parameters.capacity() * std::mem::size_of::<Box<str>>())
                    + signature
                        .parameters
                        .iter()
                        .map(|name| allocation(name.len()))
                        .sum::<usize>()
            })
            .sum::<usize>()
}

fn source_map_bytes(map: &BodySourceMap) -> usize {
    allocation(map.expr_ranges.capacity() * std::mem::size_of::<TextRange>())
        + allocation(map.pat_ranges.capacity() * std::mem::size_of::<TextRange>())
        + allocation(map.type_ref_ranges.capacity() * std::mem::size_of::<TextRange>())
}

fn body_bytes(body: &Body) -> usize {
    let mut bytes = allocation(body.params.capacity() * std::mem::size_of::<Param>())
        + allocation(body.type_params.capacity() * std::mem::size_of::<TypeParamDecl>())
        + allocation(body.exprs.capacity() * std::mem::size_of::<Expr>())
        + allocation(body.patterns.capacity() * std::mem::size_of::<Pat>())
        + allocation(body.type_refs.capacity() * std::mem::size_of::<TypeRef>());
    for type_parameter in &body.type_params {
        bytes += allocation(type_parameter.name.len());
    }
    for expr in &body.exprs {
        bytes += expr_bytes(expr);
    }
    for pattern in &body.patterns {
        bytes += pat_bytes(pattern);
    }
    for type_ref in &body.type_refs {
        bytes += type_ref_bytes(type_ref);
    }
    bytes
}

fn callable_bytes(callable: &Callable) -> usize {
    allocation(callable.name.as_ref().map_or(0, |name| name.len()))
        + allocation(callable.type_params.as_ref().map_or(0, |params| {
            params.capacity() * std::mem::size_of::<TypeParamDecl>()
        }))
        + allocation(callable.params.capacity() * std::mem::size_of::<Param>())
        + callable
            .type_params
            .iter()
            .flatten()
            .map(|parameter| allocation(parameter.name.len()))
            .sum::<usize>()
}

fn lit_bytes(lit: &Lit) -> usize {
    match lit {
        Lit::Str(text) | Lit::BigInt(text) => allocation(text.len()),
        Lit::Number(_) | Lit::Bool(_) | Lit::Null | Lit::Undefined | Lit::Regex => 0,
    }
}

fn object_member_bytes(member: &ObjectMember) -> usize {
    allocation(member.name.as_ref().map_or(0, |name| name.len()))
}

fn expr_bytes(expr: &Expr) -> usize {
    match expr {
        Expr::Lit(lit) => lit_bytes(lit),
        Expr::Name(name) => allocation(name.len()),
        Expr::Array(items) | Expr::Seq(items) | Expr::Template(items) | Expr::Block(items) => {
            allocation(items.capacity() * std::mem::size_of::<ExprId>())
        }
        Expr::Object(members) => {
            allocation(members.capacity() * std::mem::size_of::<ObjectMember>())
                + members.iter().map(object_member_bytes).sum::<usize>()
        }
        Expr::Member { name, .. } => allocation(name.as_ref().map_or(0, |name| name.len())),
        Expr::Call {
            args, type_args, ..
        } => {
            allocation(args.capacity() * std::mem::size_of::<ExprId>())
                + allocation(type_args.capacity() * std::mem::size_of::<TypeRefId>())
        }
        Expr::New {
            args, type_args, ..
        } => {
            allocation(args.capacity() * std::mem::size_of::<ExprId>())
                + allocation(type_args.capacity() * std::mem::size_of::<TypeRefId>())
        }
        Expr::Arrow(callable) | Expr::Function(callable) => callable_bytes(callable),
        Expr::Decl { declarators, .. } => {
            allocation(declarators.capacity() * std::mem::size_of::<Declarator>())
        }
        Expr::If { branches, .. } => {
            allocation(branches.capacity() * std::mem::size_of::<ExprId>())
        }
        Expr::Switch { cases, .. } => {
            allocation(cases.capacity() * std::mem::size_of::<Case>())
                + cases
                    .iter()
                    .map(|case| allocation(case.body.capacity() * std::mem::size_of::<ExprId>()))
                    .sum::<usize>()
        }
        _ => 0,
    }
}

fn pat_bytes(pattern: &Pat) -> usize {
    match pattern {
        Pat::Bind { name, .. } => allocation(name.as_ref().map_or(0, |name| name.len())),
        Pat::Object { fields, .. } => {
            allocation(fields.capacity() * std::mem::size_of::<(Option<Box<str>>, PatId)>())
                + fields
                    .iter()
                    .map(|(name, _)| allocation(name.as_ref().map_or(0, |name| name.len())))
                    .sum::<usize>()
        }
        Pat::Array { elements, .. } => {
            allocation(elements.capacity() * std::mem::size_of::<Option<PatId>>())
        }
        Pat::Wild => 0,
    }
}

fn type_ref_bytes(type_ref: &TypeRef) -> usize {
    match type_ref {
        TypeRef::Name(name) => allocation(name.len()),
        TypeRef::Generic { base, args } => {
            allocation(base.len()) + allocation(args.capacity() * std::mem::size_of::<TypeRefId>())
        }
        // The target is another arena entry, counted on its own; the id
        // itself is inline and has no heap payload.
        TypeRef::Array(_) => 0,
        TypeRef::Tuple { fields } => {
            allocation(fields.capacity() * std::mem::size_of::<(TypeRefId, bool)>())
        }
        TypeRef::Union(members) | TypeRef::Intersection(members) => {
            allocation(members.capacity() * std::mem::size_of::<TypeRefId>())
        }
        TypeRef::Function {
            params,
            param_names,
            ..
        } => {
            allocation(params.capacity() * std::mem::size_of::<TypeParam>())
                + allocation(param_names.capacity() * std::mem::size_of::<Box<str>>())
                + param_names
                    .iter()
                    .map(|name| allocation(name.len()))
                    .sum::<usize>()
        }
        TypeRef::Literal(lit) => lit_bytes(lit),
        TypeRef::Object { props, .. } => {
            allocation(
                props.capacity() * std::mem::size_of::<(Option<Box<str>>, TypeRefId, bool)>(),
            ) + props
                .iter()
                .map(|(name, _, _)| allocation(name.as_ref().map_or(0, |name| name.len())))
                .sum::<usize>()
        }
        TypeRef::Unknown => 0,
    }
}

/// One generation's text, paired with the body map it lowered.
///
/// The two texts are the **proof** the reuse decision reads: a previous def is
/// reusable exactly when its recorded span and the corresponding span of this
/// generation hold the same bytes. Nothing else is trusted — not the
/// `ItemTree`'s identity, not the file revision, not an item's name.
#[derive(Debug, Clone, Copy)]
pub struct BodyReuse<'a> {
    /// The previous generation's body map.
    pub previous: &'a BodyMap,
    /// The text `previous` was lowered from.
    pub previous_text: &'a str,
    /// The text this map is being lowered from.
    pub current_text: &'a str,
}

/// What one per-owner reuse attempt did, for the cache's hit/miss accounting
///
/// The report is measurement state only: a reused body and a freshly lowered
/// one are indistinguishable in the produced [`BodyMap`], which is the point.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OwnerHirReport {
    /// Whether an incremental build was attempted at all (`false` for a cold
    /// build, or when no previous generation was offered).
    pub considered: bool,
    /// Owners served from the previous generation.
    pub reused: usize,
    /// Owners that had to be lowered again (their text changed, or they had no
    /// previous counterpart).
    pub rebuilt: usize,
    /// Owners the two generations agree on (the def count of the incremental
    /// attempt; equals `reused + rebuilt` when `fallback` is false).
    pub owners: usize,
    /// The proof failed and the build fell closed to a whole-file rebuild. The
    /// map is the cold answer; `reused`/`rebuilt` describe the abandoned
    /// attempt.
    pub fallback: bool,
}

/// The per-owner decision state of one incremental build.
struct OwnerReuse<'a> {
    previous: &'a BodyMap,
    previous_text: &'a str,
    current_text: &'a str,
    /// The next previous def to compare against, advanced by the number of
    /// defs each lowering site actually produced.
    cursor: usize,
    reused: usize,
    rebuilt: usize,
    /// Set when the proof could not be completed (a missing counterpart, an
    /// out-of-text span, an unshiftable range). The caller discards the partial
    /// map and rebuilds cold.
    failed: bool,
}

impl OwnerReuse<'_> {
    /// The one decision point of the walk: push `owner`'s body from the
    /// previous generation when its literal source text is identical, and run
    /// `lower` otherwise.
    ///
    /// `lower` must push the defs the cold walk pushes at this site, in the
    /// same order; the cursor advances by what it actually pushed, so a site
    /// that produces no def (a node the `ItemTree` does not name) keeps the
    /// two sides aligned.
    fn def(
        &mut self,
        map: &mut BodyMap,
        owner: BodyOwner,
        span: TextRange,
        lower: impl FnOnce(&mut BodyMap),
    ) {
        let before = map.defs.len();
        let previous = self.previous.defs.get(self.cursor);
        match previous.and_then(|previous| self.rebased(previous, span)) {
            Some((body, source_map, shadowed)) => {
                map.push_def(owner, body, source_map, shadowed, span);
                self.reused += 1;
            }
            None => {
                if previous.is_none() {
                    self.failed = true;
                }
                lower(map);
                self.rebuilt += 1;
            }
        }
        self.cursor += map.defs.len() - before;
    }

    /// Clone `previous`'s HIR when the span's text is identical, rebased by the
    /// span delta. `None` means "lower this one" (the text changed); a proof
    /// that cannot be completed sets [`Self::failed`] instead.
    fn rebased(
        &mut self,
        previous: &DefWithBody,
        span: TextRange,
    ) -> Option<(Body, BodySourceMap, Vec<ShadowedAlias>)> {
        let Some(previous_text) = text_slice(self.previous_text, previous.span) else {
            self.failed = true;
            return None;
        };
        let Some(current_text) = text_slice(self.current_text, span) else {
            self.failed = true;
            return None;
        };
        if previous_text != current_text {
            return None;
        }
        let delta =
            i64::from(u32::from(span.start())) - i64::from(u32::from(previous.span.start()));
        let Some(source_map) = previous.source_map.shifted(delta) else {
            self.failed = true;
            return None;
        };
        let mut body = previous.body.clone();
        if shift_body(&mut body, delta).is_none() {
            self.failed = true;
            return None;
        }
        let Some(shadows) = self.previous.shadowed_alias_names.get(self.cursor) else {
            self.failed = true;
            return None;
        };
        let mut shifted = Vec::with_capacity(shadows.len());
        for shadow in shadows {
            match shift_shadow(shadow, delta) {
                Some(shadow) => shifted.push(shadow),
                None => {
                    self.failed = true;
                    return None;
                }
            }
        }
        Some((body, source_map, shifted))
    }
}

/// Whether two generations have the same top-level declaration structure — the
/// same `ItemTree` items in the same order, with the same kind and name.
///
/// A changed structure (an item inserted, removed, renamed or reordered)
/// changes every following `LocalId` and makes a positional per-owner proof
/// meaningless, so the incremental build refuses it and the file is rebuilt
/// whole. A changed **body** keeps this sequence intact, which is exactly the
/// edit shape this slice reuses.
fn same_item_structure(previous: &ItemTree, current: &ItemTree) -> bool {
    previous.items.len() == current.items.len()
        && previous
            .items
            .iter()
            .zip(&current.items)
            .all(|(previous, current)| {
                previous.kind == current.kind && previous.name == current.name
            })
}

/// The text at `span`, when the range is inside `text`.
fn text_slice(text: &str, span: TextRange) -> Option<&str> {
    let start = usize::try_from(u32::from(span.start())).ok()?;
    let end = usize::try_from(u32::from(span.end())).ok()?;
    text.get(start..end)
}

/// Shift the body's **own** embedded ranges (object-literal member spans; every
/// other range lives in [`BodySourceMap`]).
fn shift_body(body: &mut Body, delta: i64) -> Option<()> {
    for expr in &mut body.exprs {
        let Expr::Object(members) = expr else {
            continue;
        };
        for member in members {
            member.range = shift_range(member.range, delta)?;
            if let Some(name_range) = member.name_range {
                member.name_range = Some(shift_range(name_range, delta)?);
            }
        }
    }
    Some(())
}

fn shift_shadow(shadow: &ShadowedAlias, delta: i64) -> Option<ShadowedAlias> {
    Some(ShadowedAlias {
        name: shadow.name.clone(),
        scope: match shadow.scope {
            Some(scope) => Some(shift_range(scope, delta)?),
            None => None,
        },
    })
}

/// Lower one top-level CST node: functions become whole bodies, a variable
/// declaration flattens to one initializer body per declarator (matching the
/// ItemTree's per-declarator entries), and a class declaration lowers each of
/// its own callable member bodies.
fn lower_top_node(
    node: &GreenNode,
    range: TextRange,
    module: &mut BodyLower,
    map: &mut BodyMap,
    mut reuse: Option<&mut OwnerReuse<'_>>,
) {
    match node.kind() {
        SyntaxKind::FunctionDeclaration => {
            lower_function_top(node, range, map, reuse.as_deref_mut())
        }
        SyntaxKind::ClassDeclaration => {
            lower_class_members(node, range, map, reuse.as_deref_mut(), false);
            lower_type_members_top(node, range, module, map);
        }
        SyntaxKind::StructDeclaration => lower_type_members_top(node, range, module, map),
        SyntaxKind::InterfaceDeclaration => lower_type_members_top(node, range, module, map),
        SyntaxKind::TypeAliasDeclaration => lower_type_alias_top(node, range, module, map),
        SyntaxKind::VariableDeclaration => {
            for (child, child_range) in children_with_ranges(node, range.start()) {
                let GreenElement::Node(child_node) = child else {
                    continue;
                };
                if child_node.kind() == SyntaxKind::VariableDeclarator {
                    lower_declarator_top(&child_node, child_range, map, reuse.as_deref_mut());
                }
            }
        }
        _ => {}
    }
}

/// Register one module-level `type X = …` alias: its right-hand side is
/// lowered into the **module body's** type-ref arena, and the name is recorded
/// in [`BodyMap::alias_type_refs`] so inference can expand an annotation that
/// names it.
///
/// Two shapes stay unregistered, both the fail-closed direction:
///
/// * a **generic** alias (`type Box<T> = { v: T }`) — expanding one needs the
///   type-argument mapping of the use site, which this stage does not build;
/// * a declaration whose right-hand side is missing or not a type node.
///
/// A nested `type` declaration never reaches this function: it is a statement
/// inside a body, and [`BodyLower::lower_statement`] records its name in the
/// shadow set instead.
fn lower_type_alias_top(
    node: &GreenNode,
    range: TextRange,
    module: &mut BodyLower,
    map: &mut BodyMap,
) {
    let start = range.start();
    // `export type X = …` keeps `export` inside the same node, so the name is
    // the last identifier before the `=` rather than the second token.
    let Some(name) = direct_alias_name(node, start) else {
        return;
    };
    // A generic alias is not expanded (see this function's docs).
    if children_with_ranges(node, start).iter().any(
        |(child, _)| matches!(child, GreenElement::Node(inner) if inner.kind() == SyntaxKind::TypeParameterList),
    ) {
        return;
    }
    let Some(rhs) = child_type_exprs(node, start).into_iter().next() else {
        return;
    };
    let type_ref = module.lower_type_expr(&rhs);
    map.alias_type_refs.insert(name, type_ref);
}

/// Whether a callable node writes the generator marker (`*`) in its own
/// header. The marker is a direct token of the callable node, so no annotation
/// or default value inside a parameter or return child can supply one.
fn callable_is_generator(callable: &GreenNode, start: TextPosition) -> bool {
    tree::direct_significant_tokens_mapped(callable, start, Tok::from)
        .iter()
        .any(|token| token.text == "*")
}

fn lower_function_top(
    node: &GreenNode,
    range: TextRange,
    map: &mut BodyMap,
    reuse: Option<&mut OwnerReuse<'_>>,
) {
    let Some(item) = map.tree.items.iter().find(|item| item.range == range) else {
        return;
    };
    let owner = BodyOwner::Declaration(item.id);
    let is_generator = callable_is_generator(node, range.start());
    let lower = |map: &mut BodyMap| {
        let mut lower = BodyLower::default();
        let (type_params, params, return_type, root_expr) =
            lower.callable_parts(node, range.start(), range);
        let body = lower.finish_body(params, root_expr);
        let body = Body {
            is_generator,
            type_params,
            ret: return_type,
            declarator: None,
            ..body
        };
        let (source_map, shadowed) = lower.finish();
        map.push_def(owner, body, source_map, shadowed, range);
    };
    match reuse {
        Some(reuse) => reuse.def(map, owner, range, lower),
        None => lower(map),
    }
}

/// Lower the callable **member bodies** of one top-level class declaration,
/// plus field initializers when the caller owns that narrower contract.
///
/// A method, a constructor, an accessor and an overload group's
/// implementation are all the same [`SyntaxKind::FunctionDeclaration`] member
/// of the class body, and each one with a brace body is a body this stage can
/// lower exactly like a top-level function body — the same
/// [`BodyLower::callable_parts`] walk, so `this.m(1)` inside a method reaches
/// the shared inference query instead of the empty answer a member body gave
/// before.
///
/// Only a callable member whose body carries statements lowers. A bodyless
/// overload signature (`m(x: string): string;`) is a declaration the type
/// surface reads, not a body to infer, and an empty body has nothing to walk:
/// either would add a def that infers nothing and that the checker would then
/// visit for no reason — the same argument [`is_module_body_statement`] makes
/// for the module body. [`has_callable_body`] decides it with the walk's own
/// predicate, so the filter and the lowering cannot disagree. A struct-scoped
/// caller may additionally lower each field initializer as its own expression
/// body, keeping fields on the same exception-checking contract as methods.
///
/// The member's own name is deliberately not part of the key
/// ([`BodyOwner::ClassMember`]): an overload group spells every declaration
/// under one name, so only the position identifies which body this is.
fn lower_class_members(
    node: &GreenNode,
    range: TextRange,
    map: &mut BodyMap,
    mut reuse: Option<&mut OwnerReuse<'_>>,
    lower_field_initializers: bool,
) {
    let Some(class) = map.tree.items.iter().find(|item| item.range == range) else {
        return;
    };
    let class = class.id;
    let mut offset = range.start();
    for (position, child) in node.children().iter().enumerate() {
        let child_range = TextRange::new(offset, offset + child.text_len());
        offset += child.text_len();
        let GreenElement::Node(member) = child else {
            continue;
        };
        let owner = BodyOwner::ClassMember {
            class,
            member: u32::try_from(position).unwrap_or(u32::MAX),
        };
        if member.kind() == SyntaxKind::FunctionDeclaration && has_callable_body(&member) {
            let is_generator = callable_is_generator(&member, child_range.start());
            let lower = |map: &mut BodyMap| {
                let mut lower = BodyLower::default();
                let (type_params, params, return_type, root_expr) =
                    lower.callable_parts(&member, child_range.start(), child_range);
                let body = lower.finish_body(params, root_expr);
                let body = Body {
                    is_generator,
                    type_params,
                    ret: return_type,
                    declarator: None,
                    ..body
                };
                let (source_map, shadowed) = lower.finish();
                map.push_def(owner, body, source_map, shadowed, child_range);
            };
            match reuse.as_deref_mut() {
                Some(reuse) => reuse.def(map, owner, child_range, lower),
                None => lower(map),
            }
        } else if lower_field_initializers && member.kind() == SyntaxKind::FieldDeclaration {
            let Some((initializer, initializer_start, _)) =
                child_expressions(&children_with_ranges(&member, child_range.start())).pop()
            else {
                continue;
            };
            let mut lower = BodyLower::default();
            let root_expr = lower.lower_expression(&initializer, initializer_start);
            let body = lower.finish_body(Vec::new(), Some(root_expr));
            let (source_map, shadowed) = lower.finish();
            map.push_def(owner, body, source_map, shadowed, child_range);
        }
    }
}

/// Register the declared type of every **property** member of an interface or
/// class declaration this file writes.
///
/// The whole member surface — the interface signature flags and every lowered
/// member fact — is one [`ContainerDecl::members`] projection. The typed view
/// answers which of the body's nodes are members ([`MemberKind`]) and what each
/// member head says ([`MemberHead`]), so this stage neither walks direct
/// children itself nor re-projects the same nodes through the analysis POD.
///
/// Unregistered, all fail-closed: a member with no annotation (its type is
/// unknown, not missing), a callable head, an index/call/construct signature,
/// and a declaration the ItemTree does not name. A type parameter inside an
/// annotation lowers to its own name, which the type stage already reads as an
/// unresolved [`TypeRef::Name`] — the answer it gave before this surface
/// existed.
fn lower_type_members_top(
    node: &GreenNode,
    range: TextRange,
    module: &mut BodyLower,
    map: &mut BodyMap,
) {
    let Some(name) = map
        .tree
        .items
        .iter()
        .find(|item| item.range == range)
        .and_then(|item| item.name.clone())
    else {
        return;
    };
    // A constructor's declared parameters are lowered here, into the module
    // arena, because the `new` site's argument relation needs them and the
    // constructor body may be empty. The class's
    // name is the key, exactly like the property surface below.
    let is_class = map
        .tree
        .items
        .iter()
        .find(|item| item.range == range)
        .is_some_and(|item| {
            matches!(
                item.kind,
                crate::syntax::ast::ItemKind::Class | crate::syntax::ast::ItemKind::Struct
            )
        });
    // One body-scoped member enumeration, classified once. The parser keeps a
    // body's members as direct child nodes of the declaration, so
    // `ContainerDecl::members` is exactly "the nodes inside the braces the
    // member table recognises", in source order — the sequence the signature
    // flags and the lowered member facts below both read.
    let Some(decl) = ContainerDecl::cast(NodeRef::new(node, range.start())) else {
        return;
    };
    let members = decl.members();
    // Register the class even when it declares no constructor: "visited and
    // constructor-less" (the implicit zero-argument constructor) and "never
    // visited" (a nested declaration) must not collapse, because the first is a
    // provable empty parameter list and the second is not.
    if is_class {
        map.class_constructors
            .entry(name.clone().into())
            .or_default();
        map.class_heritage
            .insert(name.clone().into(), heritage_of(node, range.start()));
        // The class's own type-parameter list, for the `new` site's 2558 count
        // and the substitution its constructor parameters are read under
        // Lowered into the module arena, beside the constructor
        // signatures above.
        let type_params = class_type_parameter_decls(node, range.start());
        map.class_type_params
            .insert(name.clone().into(), type_params);
    } else {
        // An **interface** records which signature members it writes, so a call
        // or `new` site annotated with it can tell a callable interface from a
        // plain one. Declarations of the same name **merge** (TypeScript's
        // interface merging), so the flags accumulate instead of replacing each
        // other; a member the table cannot classify (`MemberKind::Other`) means
        // the body is a recovered parse, and no fact is recorded at all — a
        // recovered body must not produce a nominal answer.
        //
        // The parser lowers a call/construct signature member to a
        // `FunctionDeclaration` with no name; the member table already tells it
        // apart from a method by the same head reading, so the flags are the
        // kinds rather than a second scan of the head tokens.
        let mut signatures = TypeSignatures::default();
        let mut recovered = false;
        for member in &members {
            match member.kind() {
                MemberKind::CallSignature => signatures.call = true,
                MemberKind::ConstructSignature => signatures.construct = true,
                MemberKind::Other => recovered = true,
                MemberKind::Field
                | MemberKind::IndexSignature
                | MemberKind::Method
                | MemberKind::Constructor
                | MemberKind::GetAccessor
                | MemberKind::SetAccessor => {}
            }
        }
        if !recovered {
            let entry = map.type_signatures.entry(name.clone().into()).or_default();
            entry.call |= signatures.call;
            entry.construct |= signatures.construct;
        }
    }
    if members
        .iter()
        .any(|member| member.kind() == MemberKind::IndexSignature)
    {
        map.type_index_signatures.insert(name.clone().into());
    }
    for member in members {
        let Some(head) = MemberHead::cast(member.node()) else {
            continue;
        };
        let member = head.node();
        let member_range = member.range();
        if is_class && head.name_value() == "constructor" {
            let (params, names) = module.annotation_signature(member.clone());
            let ret = module.type_ref(member_range, TypeRef::Unknown);
            let signature = module.type_ref(
                member_range,
                TypeRef::Function {
                    params,
                    param_names: names.clone(),
                    ret,
                },
            );
            let facts = map
                .class_constructors
                .entry(name.clone().into())
                .or_default();
            let declared = DeclaredSignatureRef {
                signature,
                parameters: names,
            };
            if callable_has_body(&member) {
                facts.implementations.push(declared);
            } else {
                facts.signatures.push(declared);
            }
            continue;
        }
        // A class method's bodyless signatures: the declaration surface the
        // member-call overload group is gathered from.
        // Only signatures are recorded — a method with a body and no bodyless
        // declaration is not an overload group and keeps this stage's silence.
        if is_class && head.role() == ViewMemberRole::Callable && !callable_has_body(&member) {
            let (params, names) = module.annotation_signature(member.clone());
            let ret = MethodDecl::cast(member.clone())
                .and_then(|method| method.signature_return_type())
                .map(|ret| module.lower_type_node(ret))
                .unwrap_or_else(|| module.type_ref(member_range, TypeRef::Unknown));
            let signature = module.type_ref(
                member_range,
                TypeRef::Function {
                    params,
                    param_names: names.clone(),
                    ret,
                },
            );
            map.class_methods
                .entry(name.clone().into())
                .or_default()
                .signatures
                .entry(head.name_value().into())
                .or_default()
                .push(DeclaredSignatureRef {
                    signature,
                    parameters: names,
                });
            continue;
        }
        if head.role() != ViewMemberRole::Property {
            continue;
        }
        if head.type_range().is_none() {
            continue;
        }
        let Some(annotation) = head.type_annotation() else {
            continue;
        };
        let type_ref = module.lower_type_node(annotation);
        map.type_member_refs
            .entry(name.clone().into())
            .or_default()
            .insert(
                head.name_value().into(),
                TypeMemberRef {
                    type_ref,
                    optional: head.optional(),
                },
            );
    }
}

/// Whether a callable member carries the brace body that splits an overload
/// signature from its implementation.
///
/// The answer is the typed view's ([`MethodDecl::has_brace_body`]); this helper
/// only names the member-position cast. A node outside the callable set answers
/// `false`, which keeps the fail-closed direction: an unrecognised member is a
/// signature, never a silently accepted implementation.
fn callable_has_body(member: &NodeRef) -> bool {
    MethodDecl::cast(member.clone()).is_some_and(|method| method.has_brace_body())
}

/// What a class declaration's `extends` clause says.
///
/// A derived class with no constructor of its own inherits its base's
/// constructor, so the `new` relation needs to follow the edge. The three
/// states are deliberately distinct: [`Heritage::None`] proves the implicit
/// constructor is the language's zero-argument one, [`Heritage::Named`] is an
/// edge this file can follow, and [`Heritage::Unresolved`] (an expression base,
/// a qualified name, an ambient base) is one it cannot — the relation then
/// fails closed instead of assuming zero arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Heritage {
    /// The class has no `extends` clause.
    None,
    /// The class extends the plain identifier this variant carries.
    Named(Box<str>),
    /// The class has an `extends` clause whose base this lowering did not read
    /// as a plain identifier.
    Unresolved,
}

/// Read [`Heritage`] from a class declaration's typed heritage view.
///
/// The view reads the flat `<…>`/heritage token run with an angle depth, so a
/// type parameter's own `extends` (`class Box<T extends Base> extends Base {}`)
/// is not mistaken for the heritage clause. Only a **plain** base is followed:
/// a qualified base (`extends A.B`) names a member of something else whose
/// same-named local class/namespace is not the base, and a list-shaped
/// recovery (`class extends A, B`) has no single base to follow, so both fail
/// closed as [`Heritage::Unresolved`] instead of following a head identifier.
fn heritage_of(node: &GreenNode, start: TextPosition) -> Heritage {
    let Some(decl) = ContainerDecl::cast(NodeRef::new(node, start)) else {
        return Heritage::None;
    };
    let mut extends = decl
        .heritage()
        .into_iter()
        .filter(|entry| entry.relation() == HeritageRelation::Extends);
    let Some(entry) = extends.next() else {
        return Heritage::None;
    };
    if extends.next().is_some() || !entry.is_plain() {
        return Heritage::Unresolved;
    }
    match entry.name() {
        Some(name) => Heritage::Named(name.text().into()),
        None => Heritage::Unresolved,
    }
}

/// Whether a callable member carries a brace body, read with the **same**
/// statement predicate [`BodyLower::callable_parts`] uses to collect a
/// function body's statements — so the filter here and the walk there can never
/// disagree about which members have a body.
fn has_callable_body(member: &GreenNode) -> bool {
    member.children().iter().any(|child| match child {
        GreenElement::Node(child) => is_statement_child(child.kind()),
        GreenElement::Token(_) => false,
    })
}

/// Whether a member's significant tokens open with a `readonly` **modifier**.
///
/// `readonly` is a modifier only when a *property name* follows it — an
/// identifier, a string or numeric literal, or a computed `[` — so
/// `{ readonly a: number }`, `{ readonly "a": number }`, `{ readonly 1: number }`
/// and `{ readonly [k]: number }` all carry it. `{ readonly: number }` and
/// `{ readonly?: number }` declare a property *named* `readonly` (the same
/// distinction [`type_body::read_member`] makes).
fn is_readonly_modifier(tokens: &[Tok<'_>]) -> bool {
    matches!(
        (tokens.first(), tokens.get(1)),
        (
            Some(Tok {
                kind: TokenKind::Ident,
                text: "readonly",
                ..
            }),
            Some(Tok {
                kind: TokenKind::Ident
                    | TokenKind::String
                    | TokenKind::Number
                    | TokenKind::LBracket,
                ..
            })
        )
    )
}

/// The declared type parameters of a class declaration, projected from the
/// declaration's typed [`TypeParamList`](crate::syntax::typed_ast::declarations::TypeParamList).
///
/// The parser keeps the class header **flat** (no `TypeParameterList` node for
/// `class Box<T>`), so the typed view reads the same `<…>` run with the same
/// angle depth and separators. Each parameter contributes its name and its
/// `= Default` marker; the `extends` **constraint** is deliberately **not**
/// lowered (`None`), because its type syntax sits in this flat token run rather
/// than in a type node this file lowers — so a `new Box<X>(…)` whose `X`
/// violates a class parameter's constraint is a **recorded false negative**
/// rather than a fabricated 2344.
fn class_type_parameter_decls(node: &GreenNode, start: TextPosition) -> Vec<TypeParamDecl> {
    let Some(decl) = ContainerDecl::cast(NodeRef::new(node, start)) else {
        return Vec::new();
    };
    // Only a class/struct declaration's list is this file's concern: an
    // interface parameter is not the `new` site's constructor substitution.
    if !matches!(
        decl.kind(),
        crate::syntax::SyntaxKind::ClassDeclaration | crate::syntax::SyntaxKind::StructDeclaration
    ) {
        return Vec::new();
    }
    decl.type_parameters()
        .params()
        .into_iter()
        .map(|param| TypeParamDecl {
            name: param.name().text().into(),
            // The `extends` constraint is deliberately not lowered: its flat
            // token run is not a type node this file reads, so a `new Box<X>`
            // violating it is a recorded false negative rather than a
            // fabricated 2344.
            constraint: None,
            has_default: param.has_default(),
        })
        .collect()
}

/// Lower one top-level declarator into its own initializer body, keyed by
/// the declarator's ItemTree entry (its `range` is the CST node's span).
fn lower_declarator_top(
    node: &GreenNode,
    range: TextRange,
    map: &mut BodyMap,
    reuse: Option<&mut OwnerReuse<'_>>,
) {
    let Some(item) = map.tree.items.iter().find(|item| item.range == range) else {
        return;
    };
    let owner = BodyOwner::Declaration(item.id);
    let kind = match item.kind {
        crate::syntax::ast::ItemKind::Const => DeclKind::Const,
        crate::syntax::ast::ItemKind::Var => DeclKind::Var,
        _ => DeclKind::Let,
    };
    let lower = |map: &mut BodyMap| {
        let mut lower = BodyLower::default();
        let declarator = lower.lower_declarator_data(node, range.start(), kind);
        let Declarator {
            pattern,
            initializer,
            ..
        } = declarator.clone();
        let body = lower.finish_body(vec![Param::plain(pattern)], initializer);
        let body = Body {
            declarator: Some(declarator),
            ..body
        };
        let (source_map, shadowed) = lower.finish();
        map.push_def(owner, body, source_map, shadowed, range);
    };
    match reuse {
        Some(reuse) => reuse.def(map, owner, range, lower),
        None => lower(map),
    }
}

/// Whether `kind` is a value expression node kind.
fn is_expr_kind(kind: SyntaxKind) -> bool {
    matches!(
        kind,
        SyntaxKind::IdentifierExpression
            | SyntaxKind::LiteralExpression
            | SyntaxKind::ParenthesizedExpression
            | SyntaxKind::ArrayExpression
            | SyntaxKind::ObjectExpression
            | SyntaxKind::PrefixUnaryExpression
            | SyntaxKind::YieldExpression
            | SyntaxKind::PostfixUpdateExpression
            | SyntaxKind::NonNullExpression
            | SyntaxKind::BinaryExpression
            | SyntaxKind::ConditionalExpression
            | SyntaxKind::AssignmentExpression
            | SyntaxKind::SequenceExpression
            | SyntaxKind::ArrowFunctionExpression
            | SyntaxKind::FunctionExpression
            | SyntaxKind::NewExpression
            | SyntaxKind::TemplateExpression
            | SyntaxKind::TaggedTemplateExpression
            | SyntaxKind::TypeAssertionExpression
            | SyntaxKind::SatisfiesExpression
            | SyntaxKind::CallExpression
            | SyntaxKind::MemberExpression
            | SyntaxKind::ElementAccessExpression
            | SyntaxKind::OptionalChainExpression
            | SyntaxKind::ErrorExpression
            | SyntaxKind::EtsComponentExpression
    )
}

/// Whether `kind` is a statement node kind (an `if`/loop/try branch).
fn is_statement_kind(kind: SyntaxKind) -> bool {
    matches!(
        kind,
        SyntaxKind::BlockStatement
            | SyntaxKind::ExpressionStatement
            | SyntaxKind::ReturnStatement
            | SyntaxKind::ThrowStatement
            | SyntaxKind::IfStatement
            | SyntaxKind::WhileStatement
            | SyntaxKind::DoWhileStatement
            | SyntaxKind::ForStatement
            | SyntaxKind::ForInStatement
            | SyntaxKind::ForOfStatement
            | SyntaxKind::SwitchStatement
            | SyntaxKind::TryStatement
            | SyntaxKind::BreakStatement
            | SyntaxKind::ContinueStatement
            | SyntaxKind::LabeledStatement
            | SyntaxKind::DebuggerStatement
            | SyntaxKind::WithStatement
            | SyntaxKind::EmptyStatement
            | SyntaxKind::VariableDeclaration
            | SyntaxKind::FunctionDeclaration
            | SyntaxKind::TypeAliasDeclaration
            | SyntaxKind::ClassDeclaration
            | SyntaxKind::StructDeclaration
            | SyntaxKind::InterfaceDeclaration
            | SyntaxKind::EnumDeclaration
            | SyntaxKind::NamespaceDeclaration
            | SyntaxKind::ImportDeclaration
            | SyntaxKind::ExportDeclaration
    )
}

/// Whether a top-level node is a statement the synthetic module body lowers
/// (P4.4c).
///
/// A statement kind, minus the declarations that already own a def and minus
/// the module-structure declarations:
///
/// - `FunctionDeclaration` and `VariableDeclaration` lower into their own
///   defs ([`lower_top_node`]), so including them here would lower the same
///   source twice — and the stage's output is asserted without dedupe;
/// - `Class`/`Struct`/`Interface`/`Enum`/`TypeAlias`/`Namespace` declarations
///   declare types (or, for a class, a value the binder owns), and their
///   contents are not lowered in v1;
/// - `Import`/`Export` declarations are module structure, the DefMap tables'
///   and the ItemTree's business.
///
/// `ExportAssignment` (`export = f('a')`) is not a statement kind at all, so
/// it is excluded by construction: the reference does report the call inside
/// it (and TS 1203 for the assignment), this stage stays silent there.
fn is_module_body_statement(kind: SyntaxKind) -> bool {
    is_statement_kind(kind)
        && !matches!(
            kind,
            SyntaxKind::FunctionDeclaration
                | SyntaxKind::VariableDeclaration
                | SyntaxKind::ClassDeclaration
                | SyntaxKind::StructDeclaration
                | SyntaxKind::InterfaceDeclaration
                | SyntaxKind::EnumDeclaration
                | SyntaxKind::TypeAliasDeclaration
                | SyntaxKind::NamespaceDeclaration
                | SyntaxKind::ImportDeclaration
                | SyntaxKind::ExportDeclaration
        )
}

fn child_expressions(
    children: &[(GreenElement<'_>, TextRange)],
) -> Vec<(GreenNode, TextPosition, TextRange)> {
    child_nodes(children)
        .into_iter()
        .filter(|(node, _, _)| is_expr_kind(node.kind()))
        .collect()
}

/// Whether a statement-position child of a statement node is itself a
/// statement the body lowers.
///
/// Statement kinds are the obvious members. The parser adds one more shape: a
/// *nested* statement that starts with an identifier call (`f('x');`)
/// collapses to a single `CallExpression` node — the statement's own layer,
/// whose one expression child is the call (`syntax::parser::statement`,
/// `at_previous_call_start`). Only statement-position lists contain such a
/// layer: a call that merely *heads* an `if`/`while`/`for`/`switch` is an
/// operand, which the callers lower themselves and exclude by range
/// ([`child_bodies`], [`loop_parts`]).
fn is_statement_child(kind: SyntaxKind) -> bool {
    is_statement_kind(kind)
        || matches!(
            kind,
            SyntaxKind::CallExpression | SyntaxKind::EtsComponentExpression
        )
}

fn child_statements(
    children: &[(GreenElement<'_>, TextRange)],
) -> Vec<(GreenNode, TextPosition, TextRange)> {
    child_nodes(children)
        .into_iter()
        .filter(|(node, _, _)| is_statement_child(node.kind()))
        .collect()
}

/// One child node with its absolute start position and range — the shape
/// every child walk yields.
type ChildNode = (GreenNode, TextPosition, TextRange);

/// One expression operand with its start position.
type Operand = (GreenNode, TextPosition);

/// Whether the leading significant token of `children` spells `word`.
///
/// Reserved words are lexed as an identifier-kind token and compared by source
/// text (their own spelling is unambiguous — an identifier cannot also be a
/// keyword), so this is the token-level companion of the text comparisons the
/// parser itself makes. Whitespace and comments are tokens here, hence
/// [`SyntaxKind::is_trivia`]. A child *node* first means the list starts with
/// an expression, which never spells a keyword.
fn starts_with_word(children: &[(GreenElement<'_>, TextRange)], word: &str) -> bool {
    for (child, _) in children {
        match child {
            GreenElement::Token(token) => {
                if token.kind().is_trivia() {
                    continue;
                }
                return token.text() == word;
            }
            GreenElement::Node(_) => return false,
        }
    }
    false
}

/// The statement children of `children` except the head expression at `head`
/// — the condition, guard, or iterable the caller lowers itself. Ranges
/// identify the head: nodes of one child list never share a span.
fn child_bodies(
    children: &[(GreenElement<'_>, TextRange)],
    head: Option<TextRange>,
) -> Vec<ChildNode> {
    child_statements(children)
        .into_iter()
        .filter(|(_, _, range)| Some(*range) != head)
        .collect()
}

/// A loop's head operands and its body: the body is the *last* statement
/// child (the parser emits the head first, and a `for` head holds expression
/// children that are not bodies), and the operands are the expression
/// children before it.
fn loop_parts(children: &[(GreenElement<'_>, TextRange)]) -> (Vec<Operand>, Option<ChildNode>) {
    let body = child_statements(children).pop();
    let body_range = body.as_ref().map(|(_, _, range)| *range);
    let operands = child_nodes(children)
        .into_iter()
        .filter(|(node, _, range)| is_expr_kind(node.kind()) && Some(*range) != body_range)
        .map(|(node, start, _)| (node, start))
        .collect();
    (operands, body)
}

fn token_kind(token: &crate::syntax::GreenToken) -> TokenKind {
    match token.kind() {
        SyntaxKind::Token(kind) => kind,
        _ => TokenKind::Unknown,
    }
}

/// The numeric literal's value; malformed (already-recovered) literals fail.
fn parse_number(token: &str) -> Option<f64> {
    let cleaned: String = token.chars().filter(|ch| *ch != '_').collect();
    let radix_value = |digits: &str, radix: u32| -> Option<f64> {
        if digits.is_empty() {
            return None;
        }
        let mut value = 0f64;
        for digit in digits.chars() {
            value = value * f64::from(radix) + f64::from(digit.to_digit(radix)?);
        }
        Some(value)
    };
    let lower = cleaned.to_ascii_lowercase();
    if let Some(digits) = lower.strip_prefix("0x") {
        return radix_value(digits, 16);
    }
    if let Some(digits) = lower.strip_prefix("0o") {
        return radix_value(digits, 8);
    }
    if let Some(digits) = lower.strip_prefix("0b") {
        return radix_value(digits, 2);
    }
    cleaned.parse::<f64>().ok()
}

/// The bigint literal's decimal digits without the `n` suffix.
fn bigint_digits(token: &str) -> Option<Box<str>> {
    let digits = token.strip_suffix('n')?;
    let digits = digits.replace('_', "");
    let digits = digits.trim_start_matches('0');
    if digits.is_empty() {
        return Some("0".into());
    }
    digits
        .chars()
        .all(|ch| ch.is_ascii_digit())
        .then(|| digits.into())
}

/// The property name spelled by an object literal member's first token.
fn member_name(token: &Tok<'_>) -> Option<Box<str>> {
    match token.kind {
        TokenKind::Ident => Some(token.text.into()),
        TokenKind::String => Some(unquote_string(token.text)),
        TokenKind::Number | TokenKind::BigInt => Some(token.text.into()),
        _ => None,
    }
}

/// The index of an object member's own name token: a `get`/`set` accessor
/// keyword precedes it, every other member starts with its name.
fn accessor_head(first: Tok<'_>, member: &[Tok<'_>]) -> usize {
    if first.kind == TokenKind::Ident
        && matches!(first.text, "get" | "set")
        && member
            .get(1)
            .is_some_and(|token| token.kind == TokenKind::Ident)
        && member
            .get(2)
            .is_some_and(|token| token.kind == TokenKind::LParen)
    {
        1
    } else {
        0
    }
}

/// The declared name of a `type X = …` declaration node: the last identifier
/// before the `=`, so a bare declaration and `export type X = …` (which keeps
/// `export` inside the same node) agree.
fn direct_alias_name(node: &GreenNode, start: TextPosition) -> Option<Box<str>> {
    let tokens = tree::direct_significant_tokens_mapped(node, start, Tok::from);
    let end = tokens
        .iter()
        .position(|token| token.kind == TokenKind::Eq)
        .unwrap_or(tokens.len());
    tokens[..end]
        .iter()
        .rev()
        .find(|token| token.kind == TokenKind::Ident)
        .map(|token| Box::<str>::from(token.text))
}

// ------------------------------------------------- binary/unary operators

/// Whether `op` is one of the assignment spellings. The variant distinguishes
/// which reference branch the flow rule takes; this predicate is the one place
/// that answers "is this an assignment at all".
fn is_assignment_op(op: BinOp) -> bool {
    matches!(
        op,
        BinOp::Assign
            | BinOp::AssignCompound
            | BinOp::AssignNullish
            | BinOp::AssignOr
            | BinOp::AssignAnd
    )
}

/// Operator classification shared by the CST walk and the token path.
fn binary_operator(op: (TokenKind, &str)) -> Option<BinOp> {
    Some(match op.0 {
        TokenKind::Eq => BinOp::Assign,
        TokenKind::PlusEq
        | TokenKind::MinusEq
        | TokenKind::StarEq
        | TokenKind::SlashEq
        | TokenKind::PercentEq
        | TokenKind::StarStarEq
        | TokenKind::AmpEq
        | TokenKind::PipeEq
        | TokenKind::CaretEq
        | TokenKind::LtLtEq
        | TokenKind::GtGtEq
        | TokenKind::GtGtGtEq => BinOp::AssignCompound,
        TokenKind::QuestionQuestionEq => BinOp::AssignNullish,
        TokenKind::PipePipeEq => BinOp::AssignOr,
        TokenKind::AmpAmpEq => BinOp::AssignAnd,
        TokenKind::QuestionQuestion => BinOp::Nullish,
        TokenKind::PipePipe => BinOp::Or,
        TokenKind::AmpAmp => BinOp::And,
        TokenKind::Pipe => BinOp::BitOr,
        TokenKind::Caret => BinOp::BitXor,
        TokenKind::Amp => BinOp::BitAnd,
        TokenKind::EqEq => BinOp::Eq,
        TokenKind::BangEq => BinOp::Neq,
        TokenKind::EqEqEq => BinOp::StrictEq,
        TokenKind::BangEqEq => BinOp::StrictNeq,
        TokenKind::Lt => BinOp::Lt,
        TokenKind::Gt => BinOp::Gt,
        TokenKind::LtEq => BinOp::LtEq,
        TokenKind::GtEq => BinOp::GtEq,
        TokenKind::LtLt => BinOp::Shl,
        TokenKind::GtGt => BinOp::Shr,
        TokenKind::GtGtGt => BinOp::UShr,
        TokenKind::Plus => BinOp::Add,
        TokenKind::Minus => BinOp::Sub,
        TokenKind::Star => BinOp::Mul,
        TokenKind::Slash => BinOp::Div,
        TokenKind::Percent => BinOp::Mod,
        TokenKind::StarStar => BinOp::Pow,
        TokenKind::Ident => match op.1 {
            "in" => BinOp::In,
            "instanceof" => BinOp::InstanceOf,
            _ => return None,
        },
        _ => return None,
    })
}

/// Binding powers mirroring the CST parser's infix table (used only by the
/// token path, where the CST has not applied precedence).
fn binary_binding_power(op: (TokenKind, &str)) -> Option<(u8, u8)> {
    let (left, right) = match op.0 {
        TokenKind::Eq
        | TokenKind::QuestionQuestionEq
        | TokenKind::AmpAmpEq
        | TokenKind::PipePipeEq
        | TokenKind::PlusEq
        | TokenKind::MinusEq
        | TokenKind::StarEq
        | TokenKind::SlashEq
        | TokenKind::PercentEq
        | TokenKind::StarStarEq
        | TokenKind::AmpEq
        | TokenKind::PipeEq
        | TokenKind::CaretEq
        | TokenKind::LtLtEq
        | TokenKind::GtGtEq
        | TokenKind::GtGtGtEq => (2, 2),
        TokenKind::QuestionQuestion => (4, 5),
        TokenKind::PipePipe => (5, 6),
        TokenKind::AmpAmp => (6, 7),
        TokenKind::Pipe => (7, 8),
        TokenKind::Caret => (8, 9),
        TokenKind::Amp => (9, 10),
        TokenKind::EqEq | TokenKind::BangEq | TokenKind::EqEqEq | TokenKind::BangEqEq => (10, 11),
        TokenKind::Lt | TokenKind::Gt | TokenKind::LtEq | TokenKind::GtEq => (11, 12),
        TokenKind::LtLt | TokenKind::GtGt | TokenKind::GtGtGt => (12, 13),
        TokenKind::Plus | TokenKind::Minus => (13, 14),
        TokenKind::Star | TokenKind::Slash | TokenKind::Percent => (14, 15),
        TokenKind::StarStar => (15, 15),
        TokenKind::Ident if matches!(op.1, "in" | "instanceof") => (11, 12),
        _ => return None,
    };
    Some((left, right))
}

/// Unary operator classification by token.
fn unary_operator(op: (TokenKind, &str)) -> Option<UnaryOp> {
    Some(match op.0 {
        TokenKind::Exclamation => UnaryOp::Not,
        TokenKind::Tilde => UnaryOp::BitNot,
        TokenKind::Plus => UnaryOp::Plus,
        TokenKind::Minus => UnaryOp::Neg,
        TokenKind::PlusPlus | TokenKind::MinusMinus => UnaryOp::IncDec,
        TokenKind::Ident => match op.1 {
            "typeof" => UnaryOp::Typeof,
            "void" => UnaryOp::Void,
            "delete" => UnaryOp::Delete,
            "await" => UnaryOp::Await,
            _ => return None,
        },
        _ => return None,
    })
}

/// Lowers one def's expressions, patterns, and type references into arenas.
/// Recursive over the CST subtree, bounded by [`MAX_LOWER_DEPTH`].
#[derive(Default)]
struct BodyLower {
    body: Body,
    expr_ranges: Vec<TextRange>,
    pat_ranges: Vec<TextRange>,
    type_ref_ranges: Vec<TextRange>,
    depth: usize,
    /// Every nested `type X = …` **statement** this lowering writes, with the
    /// statement scope it wrote it in. The list becomes the def's own entry in
    /// [`BodyMap::shadowed_alias_names`], so it shadows a module alias only for
    /// use sites inside that declaration's block.
    shadowed_aliases: Vec<ShadowedAlias>,
    /// The ranges of the statement blocks currently being lowered, innermost
    /// last: block statements, the synthetic function body, and the switch
    /// body's CaseBlock (one scope shared by every `case`/`default` list). A
    /// nested `type` binds in the last entry. A recovered construct with no
    /// brace node (a malformed switch) leaves the stack as it was, so the
    /// declaration can still see the enclosing block — or `None` at module
    /// level — which is the fail-closed enclosing-block answer (the whole def
    /// at module level).
    shadow_scopes: Vec<TextRange>,
}

impl BodyLower {
    fn finish(self) -> (BodySourceMap, Vec<ShadowedAlias>) {
        (
            BodySourceMap {
                expr_ranges: self.expr_ranges,
                pat_ranges: self.pat_ranges,
                type_ref_ranges: self.type_ref_ranges,
            },
            self.shadowed_aliases,
        )
    }

    /// One level deeper, or `false` when the cap is hit (the position lowers
    /// as recovery and inference still answers).
    fn enter(&mut self) -> bool {
        self.depth += 1;
        if self.depth <= MAX_LOWER_DEPTH {
            true
        } else {
            self.depth -= 1;
            false
        }
    }

    fn leave(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }

    fn expr(&mut self, range: TextRange, expr: Expr) -> ExprId {
        let id = ExprId(u32::try_from(self.body.exprs.len()).expect("expr count fits u32"));
        self.body.exprs.push(expr);
        self.expr_ranges.push(range);
        id
    }

    fn pat(&mut self, range: TextRange, pat: Pat) -> PatId {
        let id = PatId(u32::try_from(self.body.patterns.len()).expect("pat count fits u32"));
        self.body.patterns.push(pat);
        self.pat_ranges.push(range);
        id
    }

    fn type_ref(&mut self, range: TextRange, ty: TypeRef) -> TypeRefId {
        let id = TypeRefId(u32::try_from(self.body.type_refs.len()).expect("type count fits u32"));
        self.body.type_refs.push(ty);
        self.type_ref_ranges.push(range);
        id
    }

    /// The site's explicit type arguments (`id<number>(1)`, `new A<number>;`),
    /// in source order, lowered into this def's type-ref arena. Empty when the
    /// site wrote none — which is every call the reference reads as an ordinary
    /// comparison.
    ///
    /// The list is looked up at the site's own level first, then **one** level
    /// inside a `ExpressionWithTypeArguments` child. Both spellings occur:
    /// `f<number>(1)` and `new C<number>(1)` hang the `TypeArguments` directly
    /// off the call node, while `new C<number>;` (no argument list) and
    /// `(f)<number>(1)` wrap the callee in an `ExpressionWithTypeArguments`
    /// node that owns the list ( review: the no-parens `new` shape was
    /// the counter-example that still reported nothing).
    fn lower_call_type_args(
        &mut self,
        children: &[(GreenElement<'_>, TextRange)],
    ) -> Vec<TypeRefId> {
        let list = |children: &[(GreenElement<'_>, TextRange)]| {
            children.iter().find_map(|(child, range)| match child {
                GreenElement::Node(node) if node.kind() == SyntaxKind::TypeArguments => {
                    Some((node.clone(), range.start()))
                }
                _ => None,
            })
        };
        let Some((list, list_start)) = list(children).or_else(|| {
            children.iter().find_map(|(child, range)| match child {
                GreenElement::Node(node)
                    if node.kind() == SyntaxKind::ExpressionWithTypeArguments =>
                {
                    let wrapped = children_with_ranges(node, range.start());
                    list(&wrapped)
                }
                _ => None,
            })
        }) else {
            return Vec::new();
        };
        child_type_exprs(&list, list_start)
            .into_iter()
            .map(|ty| self.lower_type_expr(&ty))
            .collect()
    }

    fn error_expr(&mut self) -> ExprId {
        self.expr(TextRange::empty(0u32.into()), Expr::Error)
    }

    fn finish_body(&mut self, params: Vec<Param>, root_expr: Option<ExprId>) -> Body {
        let mut body = std::mem::take(&mut self.body);
        body.params = params;
        body.root_expr = root_expr;
        body
    }

    // ------------------------------------------------------- callables

    fn lower_callable(&mut self, callable: &GreenNode, start: TextPosition) -> Callable {
        let range = TextRange::new(start, start + callable.text_len());
        let name = match callable.kind() {
            SyntaxKind::FunctionDeclaration => {
                tree::direct_significant_tokens_mapped(callable, start, Tok::from)
                    .iter()
                    .filter(|token| token.kind == TokenKind::Ident)
                    .nth(1)
                    .map(|token| token.text.into())
            }
            _ => None,
        };
        let (type_params, params, ret, body) = self.callable_parts(callable, start, range);
        Callable {
            is_async: tree::direct_significant_tokens_mapped(callable, start, Tok::from)
                .first()
                .is_some_and(|token| token.text == "async"),
            is_generator: callable_is_generator(callable, start),
            name,
            type_params: Some(type_params),
            params,
            ret,
            body,
        }
    }

    /// The declared type parameters of a callable, in source order: one entry
    /// per `TypeParameter` child of the callable's `TypeParameterList`, with
    /// its `extends` constraint lowered into this def's type-ref arena.
    ///
    /// A parameter without an `extends` clause keeps `None`; a `= Default`
    /// clause is recorded as [`TypeParamDecl::has_default`] (it bounds the
    /// accepted type-argument count) but the default's own type is not
    /// lowered, because nothing reads it. A recovered or missing list lowers
    /// to an empty list, which is exactly what a non-generic callable has.
    ///
    /// An **arrow** function's list is the one shape the parser leaves as
    /// bare tokens: it consumes `<T, U>` without building a
    /// `TypeParameterList` node, so those names are read from the arrow's own
    /// leading token run ([`Self::arrow_type_param_names`]).
    fn callable_type_params(
        &mut self,
        callable: &GreenNode,
        start: TextPosition,
    ) -> Vec<TypeParamDecl> {
        match self.type_parameter_decls(callable, start) {
            Some(type_params) => type_params,
            None => self.arrow_type_param_names(callable, start),
        }
    }

    /// The `TypeParameterList` a callable declaration writes, lowered in source
    /// order, or `None` when it has no such list.
    ///
    /// The one implementation of the name/constraint/default reading, so the
    /// callable path and anything else that lowers a list cannot drift. A
    /// **class** header has no such node at all — the parser keeps it flat, like
    /// an arrow's — so a class's list is read by
    /// [`class_type_parameter_decls`] instead, and this function is the
    /// callable's entry (with [`Self::arrow_type_param_names`] as its token-only
    /// fallback).
    fn type_parameter_decls(
        &mut self,
        declaration: &GreenNode,
        start: TextPosition,
    ) -> Option<Vec<TypeParamDecl>> {
        let (list, list_start) = children_with_ranges(declaration, start)
            .into_iter()
            .find_map(|(child, range)| match child {
                GreenElement::Node(node) if node.kind() == SyntaxKind::TypeParameterList => {
                    Some((node, range.start()))
                }
                _ => None,
            })?;
        let mut type_params = Vec::new();
        for (parameter, parameter_range) in children_with_ranges(&list, list_start) {
            let GreenElement::Node(parameter) = parameter else {
                continue;
            };
            if parameter.kind() != SyntaxKind::TypeParameter {
                continue;
            }
            let Some(name) = tree::direct_significant_tokens_mapped(
                &parameter,
                parameter_range.start(),
                Tok::from,
            )
            .iter()
            .find(|token| token.kind == TokenKind::Ident)
            .map(|token| Box::<str>::from(token.text)) else {
                continue;
            };
            let constrained = tree::direct_significant_tokens_mapped(
                &parameter,
                parameter_range.start(),
                Tok::from,
            )
            .iter()
            .any(|token| token.kind == TokenKind::Ident && token.text == "extends");
            let constraint = constrained.then(|| {
                child_type_exprs(&parameter, parameter_range.start())
                    .into_iter()
                    .next()
                    .map(|ty| self.lower_type_expr(&ty))
                    .unwrap_or_else(|| self.type_ref(parameter_range, TypeRef::Unknown))
            });
            // `= Default` is the only `=` a type parameter can carry: the
            // constraint's own type syntax sits inside a child node, so a
            // direct `=` token belongs to this declaration.
            let has_default = tree::direct_significant_tokens_mapped(
                &parameter,
                parameter_range.start(),
                Tok::from,
            )
            .iter()
            .any(|token| token.kind == TokenKind::Eq);
            type_params.push(TypeParamDecl {
                name,
                constraint,
                has_default,
            });
        }
        Some(type_params)
    }

    /// The type-parameter **names** of a generic arrow, read from the bare
    /// token run the parser leaves at the head of the node
    /// (`<T, U extends V>(…) => …`).
    ///
    /// Only the names are read: the constraint's type syntax is not a node
    /// either, so a constraint on an arrow's type parameter is not lowered,
    /// and the checker reports no constraint violation for it (a documented
    /// loss — a parser-side `TypeParameterList` would close it without any
    /// change here). The count is exact, which is what keeps
    /// `id2<number>(1)` from being reported as `Expected 0 type arguments`.
    /// A `= Default` clause is detected but not lowered, so a defaulted
    /// arrow parameter still bounds the accepted type-argument count.
    ///
    /// A callable whose first direct token is not `<` is not generic, which
    /// is every non-generic arrow and every function declaration without a
    /// list node.
    fn arrow_type_param_names(
        &mut self,
        callable: &GreenNode,
        start: TextPosition,
    ) -> Vec<TypeParamDecl> {
        let tokens = tree::direct_significant_tokens_mapped(callable, start, Tok::from);
        if tokens.first().map(|token| token.kind) != Some(TokenKind::Lt) {
            return Vec::new();
        }
        let mut names: Vec<(Box<str>, bool)> = Vec::new();
        let mut depth = 0usize;
        let mut expect_name = false;
        for token in &tokens {
            match token.kind {
                TokenKind::Lt => {
                    depth += 1;
                    expect_name = depth == 1;
                }
                TokenKind::Gt | TokenKind::GtGt | TokenKind::GtGtGt => {
                    let closes = match token.kind {
                        TokenKind::Gt => 1,
                        TokenKind::GtGt => 2,
                        _ => 3,
                    };
                    if closes >= depth {
                        break;
                    }
                    depth -= closes;
                }
                TokenKind::Comma if depth == 1 => expect_name = true,
                // `=` at the top level of the list introduces a default for
                // the name just read; the default's own type syntax is not a
                // node here, so only the flag is kept.
                TokenKind::Eq if depth == 1 => {
                    if let Some(last) = names.last_mut() {
                        last.1 = true;
                    }
                }
                TokenKind::Ident if depth == 1 && expect_name => {
                    names.push((token.text.into(), false));
                    expect_name = false;
                }
                _ => {}
            }
        }
        names
            .into_iter()
            .map(|(name, has_default)| TypeParamDecl {
                name,
                constraint: None,
                has_default,
            })
            .collect()
    }

    /// Parameters, return annotation, and body child of an arrow (with or
    /// without parens) or a function declaration. Parameter groups are the
    /// binding nodes between the top-level parens, each taking the annotation
    /// recorded just after it; a `TypeAnnotation` outside the parens is the
    /// return annotation. The parameter's shape markers are read from the
    /// depth-0 tokens between the groups: `...` precedes its binding, `?`
    /// and `=` follow it (`=` is followed by the default value's own node,
    /// which stays out of the parameter list).
    fn callable_parts(
        &mut self,
        callable: &GreenNode,
        start: TextPosition,
        range: TextRange,
    ) -> (
        Vec<TypeParamDecl>,
        Vec<Param>,
        Option<TypeRefId>,
        Option<ExprId>,
    ) {
        if !self.enter() {
            return (Vec::new(), Vec::new(), None, None);
        }
        let type_params = self.callable_type_params(callable, start);
        let mut groups: Vec<ParamGroup> = Vec::new();
        let mut return_annotation: Option<(GreenElement<'_>, TextRange)> = None;
        let mut body_child: Option<(GreenNode, TextPosition)> = None;
        // Function bodies have no BlockStatement wrapper: their statements
        // are the node's own depth-0 children, so they lower into a
        // synthetic block.
        let mut body_statements: Vec<(GreenNode, TextPosition)> = Vec::new();
        let mut depth = 0usize;
        let mut saw_paren = false;
        let mut saw_arrow = false;
        // A `...` marker belongs to the binding that follows it, so it is
        // held until the next group is pushed; `?`/`=` belong to the group
        // just pushed.
        let mut pending_rest = false;
        // A `=` marker was just read, so the next node is its default value.
        let mut pending_default = false;
        for (child, range) in children_with_ranges(callable, start) {
            match child {
                GreenElement::Token(token) => match token_kind(token) {
                    TokenKind::LParen if !saw_arrow => {
                        saw_paren = true;
                        depth += 1;
                    }
                    TokenKind::RParen if !saw_arrow => depth = depth.saturating_sub(1),
                    TokenKind::Arrow => saw_arrow = true,
                    TokenKind::Ellipsis if !saw_arrow && depth > 0 => pending_rest = true,
                    TokenKind::Question if !saw_arrow && depth > 0 => {
                        if let Some(last) = groups.last_mut() {
                            last.optional = true;
                        }
                    }
                    TokenKind::Eq if !saw_arrow && depth > 0 => {
                        if let Some(last) = groups.last_mut() {
                            last.default = true;
                        }
                        // The initializer's own node follows the `=` (the
                        // module docs: "`=` is followed by the default value's
                        // own node, which stays out of the parameter list"), so
                        // the next depth-0 non-annotation node is its value.
                        pending_default = true;
                    }
                    _ => {}
                },
                GreenElement::Node(child_node) => {
                    if saw_arrow {
                        if body_child.is_none() {
                            body_child = Some((child_node, range.start()));
                        }
                        continue;
                    }
                    let kind = child_node.kind();
                    if pending_default && kind != SyntaxKind::TypeAnnotation {
                        pending_default = false;
                        if let Some(last) = groups.last_mut() {
                            last.default_value =
                                Some((GreenElement::Node(child_node.clone()), range.start()));
                        }
                        continue;
                    }
                    if saw_paren && depth > 0 && BindingPattern::can_cast(kind) {
                        groups.push(ParamGroup {
                            element: GreenElement::Node(child_node.clone()),
                            range,
                            annotation: None,
                            optional: false,
                            rest: std::mem::take(&mut pending_rest),
                            default: false,
                            default_value: None,
                        });
                    } else if !saw_paren && kind == SyntaxKind::IdentifierExpression {
                        // The paren-less arrow's lone parameter binds itself.
                        groups.push(ParamGroup {
                            element: GreenElement::Node(child_node.clone()),
                            range,
                            annotation: None,
                            optional: false,
                            rest: false,
                            default: false,
                            default_value: None,
                        });
                    } else if kind == SyntaxKind::TypeAnnotation {
                        if depth > 0 {
                            if let Some(last) = groups.last_mut()
                                && last.annotation.is_none()
                            {
                                last.annotation =
                                    Some((GreenElement::Node(child_node.clone()), range));
                            }
                        } else {
                            return_annotation = Some((GreenElement::Node(child_node), range));
                        }
                    } else if saw_paren && depth == 0 && is_statement_child(kind) {
                        body_statements.push((child_node, range.start()));
                    }
                }
            }
        }
        let mut params = Vec::with_capacity(groups.len());
        for group in &groups {
            let ty = group
                .annotation
                .as_ref()
                .and_then(|(element, annotation_range)| {
                    self.annotation_type_ref(element.clone(), annotation_range.start())
                });
            if let GreenElement::Node(binding) = &group.element {
                let initializer =
                    group
                        .default_value
                        .as_ref()
                        .and_then(|(element, start)| match element {
                            GreenElement::Node(value) => Some(self.lower_expression(value, *start)),
                            // A token-only default (`= ...` recovered) has no
                            // expression to lower; the rule then fails closed.
                            GreenElement::Token(_) => None,
                        });
                params.push(Param {
                    pat: self.lower_pattern(NodeRef::new(binding, group.range.start()), ty, true),
                    optional: group.optional,
                    default: group.default,
                    rest: group.rest,
                    initializer,
                });
            }
        }
        let ret = match return_annotation {
            Some((GreenElement::Node(annotation), annotation_range)) => {
                self.type_annotation(&annotation, annotation_range.start())
            }
            _ => None,
        };
        let body = match body_child {
            Some((body_node, body_start)) if body_node.kind() == SyntaxKind::BlockStatement => {
                Some(self.lower_block(&body_node, body_start))
            }
            Some((body_node, body_start)) if is_expr_kind(body_node.kind()) => {
                Some(self.lower_expression(&body_node, body_start))
            }
            Some(_) => None,
            // A function *expression*'s and an object-literal method's braced
            // body is a structured `BlockStatement` child (the parser completes
            // one), unlike a function declaration's, whose statements are the
            // node's own depth-0 children. Lowering that lone block directly
            // keeps the body's shape the same as a declaration's instead of
            // nesting one block inside another.
            None if saw_paren
                && !saw_arrow
                && matches!(
                    body_statements.as_slice(),
                    [(block, _)] if block.kind() == SyntaxKind::BlockStatement
                ) =>
            {
                let (block, block_start) = &body_statements[0];
                Some(self.lower_statement(block, *block_start))
            }
            None if saw_paren && !saw_arrow => {
                // The synthetic block spans the body braces (or the whole
                // node when they are missing). It is the function body's one
                // statement scope, so a `type X` written directly in it
                // shadows use sites in the body but not outside it.
                let brace = tree::direct_significant_tokens_mapped(callable, start, Tok::from)
                    .iter()
                    .find(|token| token.kind == TokenKind::LBrace)
                    .map(|token| token.range);
                let block_range =
                    brace.map_or(range, |open| TextRange::new(open.start(), range.end()));
                self.shadow_scopes.push(block_range);
                let statements = body_statements
                    .iter()
                    .map(|(statement, statement_start)| {
                        self.lower_statement(statement, *statement_start)
                    })
                    .collect::<Vec<_>>();
                self.shadow_scopes.pop();
                Some(self.expr(block_range, Expr::Block(statements)))
            }
            None => None,
        };
        self.leave();
        (type_params, params, ret, body)
    }

    fn annotation_type_ref(
        &mut self,
        element: GreenElement<'_>,
        start: TextPosition,
    ) -> Option<TypeRefId> {
        let GreenElement::Node(annotation) = element else {
            return None;
        };
        self.type_annotation(&annotation, start)
    }
}

impl BodyLower {
    // ------------------------------------------------------ statements

    fn lower_block(&mut self, node: &GreenNode, start: TextPosition) -> ExprId {
        let range = TextRange::new(start, start + node.text_len());
        if !self.enter() {
            return self.error_expr();
        }
        self.shadow_scopes.push(range);
        let statements = children_with_ranges(node, start)
            .iter()
            .filter_map(|(child, child_range)| {
                let GreenElement::Node(child_node) = child else {
                    return None;
                };
                if is_statement_child(child_node.kind()) {
                    return Some(self.lower_statement(child_node, child_range.start()));
                }
                None
            })
            .collect::<Vec<_>>();
        self.shadow_scopes.pop();
        let id = self.expr(range, Expr::Block(statements));
        self.leave();
        id
    }

    fn lower_statement(&mut self, node: &GreenNode, start: TextPosition) -> ExprId {
        let range = TextRange::new(start, start + node.text_len());
        if !self.enter() {
            return self.error_expr();
        }
        let children = children_with_ranges(node, start);
        let expr = match node.kind() {
            SyntaxKind::BlockStatement => {
                let id = self.lower_block(node, start);
                self.leave();
                return id;
            }
            SyntaxKind::ExpressionStatement => {
                if let Some((expr, expr_start, _)) = child_expressions(&children).first() {
                    let id = self.lower_expression(expr, *expr_start);
                    self.leave();
                    return id;
                }
                Expr::Empty
            }
            SyntaxKind::ReturnStatement => {
                let operand = child_expressions(&children)
                    .first()
                    .map(|(expr, expr_start, _)| self.lower_expression(expr, *expr_start));
                Expr::Return(operand)
            }
            SyntaxKind::VariableDeclaration => self.lower_decl(node, start, &children),
            // A nested `type X = …` binds `X` in the **statement block** that
            // writes it. The declaration is recorded with that block's range so
            // a module-level alias of the same name is refused only at use
            // sites inside it (see [`BodyMap::shadowed_alias_names`], issue
            // The declaration itself carries no value.
            SyntaxKind::TypeAliasDeclaration => {
                if let Some(name) = direct_alias_name(node, start) {
                    self.shadowed_aliases.push(ShadowedAlias {
                        name,
                        scope: self.shadow_scopes.last().copied(),
                    });
                }
                Expr::Empty
            }
            SyntaxKind::IfStatement => {
                let exprs = child_expressions(&children);
                let cond = match exprs.first() {
                    Some((expr, expr_start, _)) => self.lower_expression(expr, *expr_start),
                    None => self.error_expr(),
                };
                let mut branches = Vec::new();
                for (branch, branch_start, _) in
                    &child_bodies(&children, exprs.first().map(|(_, _, range)| *range))
                {
                    branches.push(self.lower_statement(branch, *branch_start));
                }
                Expr::If { cond, branches }
            }
            SyntaxKind::WhileStatement => {
                let exprs = child_expressions(&children);
                let cond = exprs
                    .first()
                    .map(|(expr, start, _)| self.lower_expression(expr, *start));
                let body = child_bodies(&children, exprs.first().map(|(_, _, range)| *range))
                    .first()
                    .map(|(stmt, start, _)| self.lower_statement(stmt, *start));
                Expr::While { cond, body }
            }
            SyntaxKind::DoWhileStatement => {
                // The condition follows the body in a `do`/`while`.
                let exprs = child_expressions(&children);
                let cond = exprs
                    .last()
                    .map(|(expr, start, _)| self.lower_expression(expr, *start));
                let body = child_bodies(&children, exprs.last().map(|(_, _, range)| *range))
                    .first()
                    .map(|(stmt, start, _)| self.lower_statement(stmt, *start));
                Expr::DoWhile { body, cond }
            }
            SyntaxKind::ForStatement => {
                let decl = child_nodes(&children)
                    .into_iter()
                    .find(|(node, _, _)| node.kind() == SyntaxKind::VariableDeclaration);
                let body = child_statements(&children).pop();
                let body_range = body.as_ref().map(|(_, _, range)| *range);
                // The head's own `;` separators decide which slot each operand
                // belongs to. Consuming the operands positionally shifts every
                // later operand left when a slot is empty — `for (; fail(); )`
                // put the condition in `init` and left `cond` `None`, so the
                // loop read as infinite and the reference's TS 2366 for a
                // `never`-returning condition was lost. A `;` at the head's own
                // depth (its first `(` opens it) advances the slot instead, and
                // an operand that is the body is skipped by range exactly like
                // [`loop_parts`] skips it.
                let mut depth = 0usize;
                let mut slot = 0usize;
                let mut init = None;
                let mut cond = None;
                let mut update = None;
                for (child, range) in &children {
                    match child {
                        GreenElement::Token(token) => match token_kind(token) {
                            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => {
                                depth += 1
                            }
                            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                                depth = depth.saturating_sub(1);
                            }
                            TokenKind::Semi if depth == 1 => slot += 1,
                            _ => {}
                        },
                        GreenElement::Node(node) => {
                            if Some(*range) == body_range || !is_expr_kind(node.kind()) {
                                continue;
                            }
                            let expression = self.lower_expression(node, range.start());
                            match slot {
                                0 => init = Some(expression),
                                1 => cond = Some(expression),
                                _ => update = Some(expression),
                            }
                        }
                    }
                }
                // A declared initializer nests its own expressions, so it is not
                // one of the head operands; it always occupies the first slot.
                let init = match decl {
                    Some((decl_node, decl_start, _)) => {
                        Some(self.lower_statement(&decl_node, decl_start))
                    }
                    None => init,
                };
                let body = body.map(|(stmt, start, _)| self.lower_statement(&stmt, start));
                Expr::For {
                    init,
                    cond,
                    update,
                    body,
                }
            }
            SyntaxKind::ForInStatement | SyntaxKind::ForOfStatement => {
                let decl = child_nodes(&children)
                    .into_iter()
                    .find(|(node, _, _)| node.kind() == SyntaxKind::VariableDeclaration);
                let (operands, body) = loop_parts(&children);
                let (head, iterable) = match decl {
                    Some((decl_node, decl_start, _)) => {
                        let head = Some(self.lower_statement(&decl_node, decl_start));
                        let iterable = operands
                            .first()
                            .map(|(expr, start)| self.lower_expression(expr, *start));
                        (head, iterable)
                    }
                    None => {
                        let head = operands
                            .first()
                            .map(|(expr, start)| self.lower_expression(expr, *start));
                        let iterable = operands
                            .get(1)
                            .map(|(expr, start)| self.lower_expression(expr, *start));
                        (head, iterable)
                    }
                };
                let body = body.map(|(stmt, start, _)| self.lower_statement(&stmt, start));
                Expr::ForIn {
                    head,
                    iterable,
                    body,
                }
            }
            SyntaxKind::SwitchStatement => {
                // The switch body's braces are the **CaseBlock** scope: every
                // `case`/`default` statement list shares it (the reference's
                // switch-scope rule, mirrored by `analysis::scope`'s block for
                // the same statement). A nested `type X` written directly in a
                // case binds here, so a read after the switch is outside it and
                // must not be shadowed; a case with its own `{ … }` nests one
                // more block on top. A recovered switch with a `{` but no
                // matching `}` (the reachable shape) leaves the stack unchanged
                // (enclosing block, fail-closed).
                let body_scope = children.iter().fold(
                    (None, None),
                    |(open, close), (child, range)| match child {
                        GreenElement::Token(token) if token_kind(token) == TokenKind::LBrace => {
                            (open.or(Some(range.start())), close)
                        }
                        GreenElement::Token(token) if token_kind(token) == TokenKind::RBrace => {
                            (open, Some(range.end()))
                        }
                        _ => (open, close),
                    },
                );
                let mut pushed = false;
                if let (Some(open), Some(close)) = body_scope {
                    self.shadow_scopes.push(TextRange::new(open, close));
                    pushed = true;
                }
                let nodes = child_nodes(&children);
                let mut cases: Vec<Case> = Vec::new();
                for (node, start, _) in &nodes {
                    if node.kind() == SyntaxKind::SwitchCase {
                        let case_children = children_with_ranges(node, *start);
                        // A `default:` clause has no guard: its first child is
                        // the `default` keyword, so every expression child is a
                        // statement body (a bare `fail();` is lowered as one
                        // [`Expr::Call`] node, `is_statement_child`). Taking the
                        // first expression as a guard would lower that call as
                        // the *guard* of an empty `default` body, which both
                        // loses the statement and lets the missing-return rule
                        // read the `default` as falling out. `case <expr>:`
                        // keeps its guard, and the guard's range still selects
                        // it out of the body statements.
                        let has_guard = !starts_with_word(&case_children, "default");
                        let guard_child = has_guard
                            .then(|| child_expressions(&case_children).first().cloned())
                            .flatten();
                        let guard_range = guard_child.as_ref().map(|(_, _, range)| *range);
                        let guard = guard_child
                            .map(|(expr, expr_start, _)| self.lower_expression(&expr, expr_start));
                        let mut body = Vec::new();
                        for (stmt, stmt_start, _) in &child_bodies(&case_children, guard_range) {
                            body.push(self.lower_statement(stmt, *stmt_start));
                        }
                        cases.push(Case { expr: guard, body });
                    } else if is_statement_kind(node.kind()) {
                        // A statement before the first `case` is dropped: the
                        // reference reports nothing there (`switch (1) {
                        // f('y'); }` is silent), so neither does this stage.
                        let statement = self.lower_statement(node, *start);
                        match cases.last_mut() {
                            Some(case) => case.body.push(statement),
                            None => cases.push(Case {
                                expr: None,
                                body: vec![statement],
                            }),
                        }
                    }
                }
                if pushed {
                    self.shadow_scopes.pop();
                }
                let discriminant = child_expressions(&children)
                    .first()
                    .map(|(expr, start, _)| self.lower_expression(expr, *start));
                Expr::Switch {
                    discriminant,
                    cases,
                }
            }
            SyntaxKind::TryStatement => {
                let nodes = child_nodes(&children);
                let mut block = None;
                let mut catch_binding = None;
                let mut catch_block = None;
                let mut finally_block = None;
                for (node, start, _) in &nodes {
                    match node.kind() {
                        SyntaxKind::BlockStatement if block.is_none() => {
                            block = Some(self.lower_block(node, *start));
                        }
                        SyntaxKind::CatchClause => {
                            let clause = children_with_ranges(node, *start);
                            catch_binding = child_nodes(&clause)
                                .iter()
                                .find(|(binding, _, _)| BindingPattern::can_cast(binding.kind()))
                                .map(|(binding, start, _)| {
                                    self.lower_pattern(NodeRef::new(binding, *start), None, true)
                                });
                            catch_block = child_nodes(&clause)
                                .iter()
                                .find(|(block, _, _)| block.kind() == SyntaxKind::BlockStatement)
                                .map(|(block, start, _)| self.lower_block(block, *start));
                        }
                        SyntaxKind::FinallyClause => {
                            let clause = children_with_ranges(node, *start);
                            finally_block = child_nodes(&clause)
                                .iter()
                                .find(|(block, _, _)| block.kind() == SyntaxKind::BlockStatement)
                                .map(|(block, start, _)| self.lower_block(block, *start));
                        }
                        _ => {}
                    }
                }
                Expr::Try {
                    block,
                    catch_binding,
                    catch_block,
                    finally_block,
                }
            }
            SyntaxKind::ThrowStatement => {
                let operand = child_expressions(&children)
                    .first()
                    .map(|(expr, start, _)| self.lower_expression(expr, *start));
                Expr::Throw(operand)
            }
            SyntaxKind::LabeledStatement => {
                let body = child_statements(&children)
                    .first()
                    .map(|(stmt, start, _)| self.lower_statement(stmt, *start));
                Expr::Labeled(body)
            }
            SyntaxKind::WithStatement => {
                let exprs = child_expressions(&children);
                let cond = exprs
                    .first()
                    .map(|(expr, start, _)| self.lower_expression(expr, *start));
                let body = child_bodies(&children, exprs.first().map(|(_, _, range)| *range))
                    .first()
                    .map(|(stmt, start, _)| self.lower_statement(stmt, *start));
                Expr::With { cond, body }
            }
            SyntaxKind::FunctionDeclaration => {
                let callable = self.lower_callable(node, start);
                Expr::Function(callable)
            }
            // The parser's call-statement layer (`f('x');` in a nested
            // position): the node *is* the statement and its one expression
            // child is the call it stands for. Lowering the node itself would
            // fabricate a second, argument-less call around the real one.
            SyntaxKind::CallExpression => match child_expressions(&children).first() {
                Some((expr, expr_start, _)) => {
                    let id = self.lower_expression(expr, *expr_start);
                    self.leave();
                    return id;
                }
                None => Expr::Empty,
            },
            SyntaxKind::EtsComponentExpression => {
                let id = self.lower_expression(node, start);
                self.leave();
                return id;
            }
            _ => Expr::Empty,
        };
        let id = self.expr(range, expr);
        self.leave();
        id
    }

    fn lower_decl(
        &mut self,
        node: &GreenNode,
        start: TextPosition,
        children: &[(GreenElement<'_>, TextRange)],
    ) -> Expr {
        let kind = match first_word_token(node, start) {
            Some("const") => DeclKind::Const,
            Some("var") => DeclKind::Var,
            _ => DeclKind::Let,
        };
        let mut declarators = Vec::new();
        for (child, child_range) in children {
            let GreenElement::Node(child_node) = child else {
                continue;
            };
            if child_node.kind() == SyntaxKind::VariableDeclarator {
                declarators.push(self.lower_declarator_data(child_node, child_range.start(), kind));
            }
        }
        Expr::Decl { kind, declarators }
    }

    fn lower_declarator_data(
        &mut self,
        node: &GreenNode,
        start: TextPosition,
        kind: DeclKind,
    ) -> Declarator {
        let children = children_with_ranges(node, start);
        let type_ref = children.iter().find_map(|(child, range)| {
            let GreenElement::Node(annotation) = child else {
                return None;
            };
            if annotation.kind() != SyntaxKind::TypeAnnotation {
                return None;
            }
            self.type_annotation(annotation, range.start())
        });
        let pattern = children.iter().find_map(|(child, range)| {
            let GreenElement::Node(binding) = child else {
                return None;
            };
            if !BindingPattern::can_cast(binding.kind()) {
                return None;
            }
            Some(self.lower_pattern(
                NodeRef::new(binding, range.start()),
                type_ref,
                !matches!(kind, DeclKind::Const),
            ))
        });
        let initializer = children.iter().rev().find_map(|(child, range)| {
            let GreenElement::Node(expr) = child else {
                return None;
            };
            if !is_expr_kind(expr.kind()) {
                return None;
            }
            Some(self.lower_expression(expr, range.start()))
        });
        Declarator {
            pattern: pattern.unwrap_or_else(|| self.pat(TextRange::empty(start), Pat::Wild)),
            type_ref,
            initializer,
        }
    }
}

impl BodyLower {
    // ----------------------------------------------------- expressions

    fn lower_expression(&mut self, node: &GreenNode, start: TextPosition) -> ExprId {
        let range = TextRange::new(start, start + node.text_len());
        if !self.enter() {
            return self.error_expr();
        }
        let children = children_with_ranges(node, start);
        let expr = self.build_expression(node, start, &children);
        let id = self.expr(range, expr);
        self.leave();
        id
    }

    fn build_expression(
        &mut self,
        node: &GreenNode,
        start: TextPosition,
        children: &[(GreenElement<'_>, TextRange)],
    ) -> Expr {
        match node.kind() {
            SyntaxKind::IdentifierExpression => {
                let text =
                    tree::first_significant_token(node, start).map(|(token, _)| token.text());
                match text {
                    Some("true") => Expr::Lit(Lit::Bool(true)),
                    Some("false") => Expr::Lit(Lit::Bool(false)),
                    Some("null") => Expr::Lit(Lit::Null),
                    Some("undefined") => Expr::Lit(Lit::Undefined),
                    Some("this" | "$$this") => Expr::This,
                    _ => Expr::Name(first_identifier(node, start)),
                }
            }
            SyntaxKind::LiteralExpression => self.lower_literal(node, start),
            SyntaxKind::ParenthesizedExpression => match child_expressions(children).first() {
                Some((inner, inner_start, _)) => {
                    Expr::Paren(self.lower_expression(inner, *inner_start))
                }
                None => Expr::Error,
            },
            SyntaxKind::ArrayExpression => {
                let mut elements = Vec::new();
                for (child, child_start, _) in &child_nodes(children) {
                    if is_expr_kind(child.kind()) {
                        elements.push(self.lower_expression(child, *child_start));
                    } else if child.kind() == SyntaxKind::SpreadElement {
                        elements.push(self.lower_spread(child, *child_start));
                    }
                }
                Expr::Array(elements)
            }
            SyntaxKind::ObjectExpression => {
                let members = self.lower_object(node, start);
                Expr::Object(members)
            }
            SyntaxKind::PrefixUnaryExpression => {
                let operands = child_expressions(children);
                let Some((operand, operand_start, _)) = operands.first() else {
                    return Expr::Error;
                };
                let token = first_token_of(node, start);
                let Some(op) = token.and_then(|tok| unary_operator((tok.kind, tok.text))) else {
                    return Expr::Error;
                };
                Expr::Unary {
                    op,
                    operand: self.lower_expression(operand, *operand_start),
                }
            }
            SyntaxKind::PostfixUpdateExpression => {
                let operands = child_expressions(children);
                let Some((operand, operand_start, _)) = operands.first() else {
                    return Expr::Error;
                };
                Expr::Unary {
                    op: UnaryOp::IncDec,
                    operand: self.lower_expression(operand, *operand_start),
                }
            }
            SyntaxKind::NonNullExpression => match child_expressions(children).first() {
                Some((inner, inner_start, _)) => {
                    Expr::Paren(self.lower_expression(inner, *inner_start))
                }
                None => Expr::Error,
            },
            SyntaxKind::BinaryExpression => {
                let operands = child_expressions(children);
                let (Some((lhs, lhs_start, _)), Some((rhs, rhs_start, _))) =
                    (operands.first().cloned(), operands.get(1).cloned())
                else {
                    return Expr::Error;
                };
                let op = tree::direct_significant_tokens_mapped(node, start, Tok::from)
                    .iter()
                    .find_map(|token| binary_operator((token.kind, token.text)));
                let Some(op) = op else {
                    return Expr::Error;
                };
                Expr::Binary {
                    op,
                    lhs: self.lower_expression(&lhs, lhs_start),
                    rhs: self.lower_expression(&rhs, rhs_start),
                }
            }
            SyntaxKind::ConditionalExpression => {
                let operands = child_expressions(children);
                let (
                    Some((cond, cond_start, _)),
                    Some((then, then_start, _)),
                    Some((els, els_start, _)),
                ) = (
                    operands.first().cloned(),
                    operands.get(1).cloned(),
                    operands.get(2).cloned(),
                )
                else {
                    return Expr::Error;
                };
                Expr::Cond {
                    cond: self.lower_expression(&cond, cond_start),
                    then: self.lower_expression(&then, then_start),
                    els: self.lower_expression(&els, els_start),
                }
            }
            SyntaxKind::AssignmentExpression => {
                let operands = child_expressions(children);
                let (Some((target, target_start, _)), Some((value, value_start, _))) =
                    (operands.first().cloned(), operands.get(1).cloned())
                else {
                    return Expr::Error;
                };
                let Some(op) = first_token_of(node, start)
                    .and_then(|tok| binary_operator((tok.kind, tok.text)))
                else {
                    return Expr::Error;
                };
                Expr::Binary {
                    op,
                    lhs: self.lower_expression(&target, target_start),
                    rhs: self.lower_expression(&value, value_start),
                }
            }
            SyntaxKind::SequenceExpression => {
                let operands = child_expressions(children);
                let lowered = operands
                    .iter()
                    .map(|(expr, start, _)| self.lower_expression(expr, *start))
                    .collect::<Vec<_>>();
                if lowered.is_empty() {
                    return Expr::Error;
                }
                Expr::Seq(lowered)
            }
            SyntaxKind::ArrowFunctionExpression => {
                let callable = self.lower_callable(node, start);
                Expr::Arrow(callable)
            }
            // A `function` expression is a value like an arrow: the parser
            // completes it as its own node, and `callable_parts` reads its
            // parameters, return annotation and statement body exactly as it
            // reads a declaration's. Lowering it to a recovered shape here used
            // to leave the callable untyped, which is why an IIFE written with
            // `function` had no callee for the flow walk to read and a
            // `const f = function (): T { … }` initializer declared nothing.
            SyntaxKind::FunctionExpression => {
                let callable = self.lower_callable(node, start);
                Expr::Function(callable)
            }
            SyntaxKind::NewExpression => {
                // The callee is the first **child node**, whatever shape the
                // parser gave it. It is not necessarily one of
                // [`is_expr_kind`]'s members: a `new` with a type-argument list
                // and no argument list (`new A<T>;`) wraps the callee in an
                // `ExpressionWithTypeArguments` node that the expression
                // predicate deliberately does not classify (it is a *call-site*
                // wrapper, not a value). Reading `child_expressions` here used
                // to drop that callee entirely, so the whole site lowered to the
                // recovery sentinel and neither its count nor its arity could
                // be reported.
                let Some((callee, callee_start, _)) = child_nodes(children).into_iter().next()
                else {
                    return Expr::Error;
                };
                if callee.kind() == SyntaxKind::CallExpression {
                    // `new C(…)` parses its arguments through the postfix call
                    // shape, so the callee node is a CallExpression. Its
                    // `TypeArguments` node is the `new` site's own type-argument
                    // list (`new Box<number>(1)`), which the postfix call put
                    // there because the `new` production hands its callee to
                    // the same postfix parser a call uses.
                    let call_children = children_with_ranges(&callee, callee_start);
                    let call_operands = child_expressions(&call_children);
                    let mut args = Vec::new();
                    for (arg, arg_start, _) in call_operands.iter().skip(1) {
                        args.push(self.lower_expression(arg, *arg_start));
                    }
                    return match call_operands.first().cloned() {
                        Some((inner, inner_start, _)) => Expr::New {
                            callee: self.lower_expression(&inner, inner_start),
                            args,
                            type_args: self.lower_call_type_args(&call_children),
                        },
                        None => Expr::Error,
                    };
                }
                if callee.kind() == SyntaxKind::ExpressionWithTypeArguments {
                    // `new A<T>;` — no argument list. The parser wraps the
                    // callee in an `ExpressionWithTypeArguments` node
                    // (`NewExpression → ExpressionWithTypeArguments →
                    // [IdentifierExpression, TypeArguments]`), so the site's
                    // list is the wrapper's, not a call's ( review:
                    // this shape used to lower `type_args` to an empty list and
                    // therefore reported neither the count nor the arity).
                    let wrapped = children_with_ranges(&callee, callee_start);
                    let type_args = self.lower_call_type_args(&wrapped);
                    return match child_expressions(&wrapped).first().cloned() {
                        Some((inner, inner_start, _)) => Expr::New {
                            callee: self.lower_expression(&inner, inner_start),
                            args: Vec::new(),
                            type_args,
                        },
                        None => Expr::Error,
                    };
                }
                Expr::New {
                    callee: self.lower_expression(&callee, callee_start),
                    args: Vec::new(),
                    type_args: Vec::new(),
                }
            }
            SyntaxKind::TemplateExpression => {
                let interpolations = child_expressions(children)
                    .iter()
                    .map(|(expr, start, _)| self.lower_expression(expr, *start))
                    .collect::<Vec<_>>();
                Expr::Template(interpolations)
            }
            SyntaxKind::TaggedTemplateExpression => {
                let tag = child_expressions(children)
                    .first()
                    .map(|(tag, start, _)| self.lower_expression(tag, *start));
                Expr::TaggedTemplate(tag)
            }
            SyntaxKind::SpreadElement => Expr::Spread(self.spread_operand(node, start)),
            SyntaxKind::TypeAssertionExpression | SyntaxKind::SatisfiesExpression => {
                self.lower_assertion(node, start, children)
            }
            SyntaxKind::CallExpression => {
                let operands = child_expressions(children);
                let Some((callee, callee_start, _)) = operands.first() else {
                    return Expr::Error;
                };
                let mut args = Vec::new();
                for (child, child_start, _) in &child_nodes(children) {
                    if child.kind() == SyntaxKind::SpreadElement {
                        args.push(self.lower_spread(child, *child_start));
                    }
                }
                for (arg, arg_start, _) in operands.iter().skip(1) {
                    args.push(self.lower_expression(arg, *arg_start));
                }
                Expr::Call {
                    callee: self.lower_expression(callee, *callee_start),
                    args,
                    type_args: self.lower_call_type_args(children),
                }
            }
            SyntaxKind::MemberExpression => {
                let objects = child_expressions(children);
                let Some((object, object_start, _)) = objects.first() else {
                    return Expr::Error;
                };
                let name = member_name_token(node, start).map(|name| name.into());
                Expr::Member {
                    object: self.lower_expression(object, *object_start),
                    name,
                    optional: false,
                }
            }
            SyntaxKind::OptionalChainExpression => {
                let operands = child_expressions(children);
                let indexed = children
                    .iter()
                    .any(|(child, _)| matches!(child, GreenElement::Token(token) if token_kind(token) == TokenKind::LBracket));
                let Some((object, object_start, _)) = operands.first() else {
                    return Expr::Error;
                };
                if indexed {
                    let index = operands
                        .get(1)
                        .map(|(index, start, _)| self.lower_expression(index, *start))
                        .unwrap_or_else(|| self.error_expr());
                    Expr::Element {
                        object: self.lower_expression(object, *object_start),
                        index,
                        optional: true,
                    }
                } else {
                    let name = member_name_token(node, start).map(|name| name.into());
                    Expr::Member {
                        object: self.lower_expression(object, *object_start),
                        name,
                        optional: true,
                    }
                }
            }
            SyntaxKind::ElementAccessExpression => {
                let operands = child_expressions(children);
                let (Some((object, object_start, _)), Some((index, index_start, _))) =
                    (operands.first().cloned(), operands.get(1).cloned())
                else {
                    return Expr::Error;
                };
                Expr::Element {
                    object: self.lower_expression(&object, object_start),
                    index: self.lower_expression(&index, index_start),
                    optional: false,
                }
            }
            SyntaxKind::YieldExpression => {
                let operand = child_expressions(children)
                    .first()
                    .map(|(expr, start, _)| self.lower_expression(expr, *start));
                Expr::Yield(operand)
            }
            SyntaxKind::ErrorExpression => Expr::Error,
            SyntaxKind::EtsComponentExpression => {
                let nodes = child_nodes(children);
                let Some((call, call_start, _)) = nodes
                    .iter()
                    .find(|(child, _, _)| child.kind() == SyntaxKind::CallExpression)
                else {
                    return Expr::Error;
                };
                let body = nodes
                    .iter()
                    .find(|(child, _, _)| child.kind() == SyntaxKind::BlockStatement)
                    .map(|(body, body_start, _)| self.lower_block(body, *body_start));
                let attributes = child_expressions(children)
                    .into_iter()
                    .filter(|(child, _, _)| child.kind() != SyntaxKind::CallExpression)
                    .map(|(attribute, attribute_start, _)| {
                        self.lower_expression(&attribute, attribute_start)
                    })
                    .collect();
                Expr::Component {
                    call: self.lower_expression(call, *call_start),
                    body,
                    attributes,
                }
            }
            _ => Expr::Empty,
        }
    }
}

impl BodyLower {
    // -------------------------------------------- literal & small shapes

    fn lower_literal(&mut self, node: &GreenNode, start: TextPosition) -> Expr {
        let token = first_token_of(node, start);
        let Some(token) = token else {
            return Expr::Error;
        };
        match token.kind {
            TokenKind::Number => {
                parse_number(token.text).map_or(Expr::Error, |value| Expr::Lit(Lit::Number(value)))
            }
            TokenKind::BigInt => bigint_digits(token.text)
                .map_or(Expr::Error, |digits| Expr::Lit(Lit::BigInt(digits))),
            TokenKind::String => Expr::Lit(Lit::Str(unquote_string(token.text))),
            TokenKind::Template => Expr::Template(Vec::new()),
            TokenKind::Regex => Expr::Lit(Lit::Regex),
            _ => Expr::Error,
        }
    }

    fn spread_operand(&mut self, node: &GreenNode, start: TextPosition) -> Option<ExprId> {
        let children = children_with_ranges(node, start);
        child_expressions(&children)
            .first()
            .map(|(operand, start, _)| self.lower_expression(operand, *start))
    }

    fn lower_spread(&mut self, node: &GreenNode, start: TextPosition) -> ExprId {
        let range = TextRange::new(start, start + node.text_len());
        let operand = self.spread_operand(node, start);
        self.expr(range, Expr::Spread(operand))
    }

    fn lower_assertion(
        &mut self,
        node: &GreenNode,
        start: TextPosition,
        children: &[(GreenElement<'_>, TextRange)],
    ) -> Expr {
        let angle = first_token_of(node, start).is_some_and(|tok| tok.kind == TokenKind::Lt);
        let operands = child_expressions(children);
        let types = child_type_exprs(node, start);
        let inner = if angle {
            operands.last()
        } else {
            operands.first()
        };
        let Some((inner, inner_start, _)) = inner else {
            return Expr::Error;
        };
        let is_satisfies = node.kind() == SyntaxKind::SatisfiesExpression;
        // `as const` spells the keyword `const` as the annotation: the
        // operand type stays untouched (TS keeps the literal).
        let as_const = !is_satisfies
            && types
                .first()
                .is_some_and(|ty| ty.syntax().text() == "const");
        let ty = if is_satisfies || as_const {
            None
        } else {
            types.first().map(|ty| self.lower_type_expr(ty))
        };
        Expr::Assert {
            inner: self.lower_expression(inner, *inner_start),
            ty,
        }
    }
}

impl BodyLower {
    // -------------------------------------------------------- patterns

    fn lower_pattern(&mut self, node: NodeRef, ty: Option<TypeRefId>, mutable: bool) -> PatId {
        let range = node.range();
        let Some(pattern) = BindingPattern::at(node) else {
            return self.pat(range, Pat::Wild);
        };
        let pat = match pattern.kind() {
            SyntaxKind::BindingIdentifier => Pat::Bind {
                name: Some(
                    pattern
                        .name()
                        .map_or_else(Box::default, |name| name.text().into()),
                ),
                ty,
                mutable,
            },
            SyntaxKind::ObjectBindingPattern => {
                let mut fields = Vec::new();
                let mut rest = None;
                for element in pattern.elements() {
                    if element.role() == BindingElementRole::Rest {
                        rest = element
                            .target()
                            .map(|sub| self.lower_pattern(sub, None, mutable));
                    } else {
                        let name = element.property_name();
                        let sub = element
                            .target()
                            .map(|sub| self.lower_pattern(sub, None, mutable))
                            .unwrap_or_else(|| self.pat(element.range(), Pat::Wild));
                        fields.push((name, sub));
                    }
                }
                Pat::Object { fields, rest }
            }
            SyntaxKind::ArrayBindingPattern => {
                let mut elements = Vec::new();
                let mut rest = None;
                for slot in pattern.slots() {
                    let Some(element) = slot else {
                        elements.push(None);
                        continue;
                    };
                    if element.role() == BindingElementRole::Rest {
                        rest = element
                            .target()
                            .map(|sub| self.lower_pattern(sub, None, mutable));
                    } else {
                        elements.push(
                            element
                                .target()
                                .map(|sub| self.lower_pattern(sub, None, mutable)),
                        );
                    }
                }
                Pat::Array { elements, rest }
            }
            _ => Pat::Wild,
        };
        self.pat(range, pat)
    }
}

impl BodyLower {
    // --------------------------------------------------- type lowering

    /// The inner type of a `: Type` annotation.
    fn type_annotation(&mut self, node: &GreenNode, start: TextPosition) -> Option<TypeRefId> {
        TypeAnnotation::at(NodeRef::new(node, start))
            .and_then(|annotation| annotation.ty())
            .map(|ty| self.lower_type_expr(&ty))
    }

    /// Lower a node that the caller already knows is a type production.
    ///
    /// [`TypeExpr`] is the classification: a recovered position that is not a
    /// type production keeps the recovery sentinel at its own range, which is
    /// what the previous kind table answered too.
    fn lower_type_node(&mut self, node: NodeRef) -> TypeRefId {
        match TypeExpr::at(node.clone()) {
            Some(ty) => self.lower_type_expr(&ty),
            None => self.type_ref(node.range(), TypeRef::Unknown),
        }
    }

    fn lower_type_expr(&mut self, ty: &TypeExpr) -> TypeRefId {
        let range = ty.range();
        let start = range.start();
        if !self.enter() {
            return self.type_ref(range, TypeRef::Unknown);
        }
        let lowered = match ty {
            TypeExpr::Ref(_) => TypeRef::Name(first_identifier(ty.syntax(), start)),
            TypeExpr::Qualified(_) => TypeRef::Name(type_path(ty.syntax(), start)),
            TypeExpr::Generic(generic) => {
                let base = generic.base().map_or_else(String::new, |base| {
                    type_path(base.syntax(), start).to_string()
                });
                let args = generic
                    .arguments()
                    .map(|argument| self.lower_type_expr(&argument))
                    .collect::<Vec<_>>();
                TypeRef::Generic {
                    base: base.into(),
                    args,
                }
            }
            TypeExpr::Array(array) => {
                let element = array
                    .element()
                    .map(|element| self.lower_type_expr(&element))
                    .unwrap_or_else(|| self.type_ref(range, TypeRef::Unknown));
                TypeRef::Array(element)
            }
            TypeExpr::IndexedAccess(_) => TypeRef::Unknown,
            TypeExpr::Tuple(tuple) => {
                let fields = tuple
                    .elements()
                    .map(|element| (self.lower_type_expr(&element), false))
                    .collect::<Vec<_>>();
                TypeRef::Tuple { fields }
            }
            TypeExpr::Union(union) => {
                let members = union
                    .operands()
                    .map(|member| self.lower_type_expr(&member))
                    .collect::<Vec<_>>();
                TypeRef::Union(members)
            }
            TypeExpr::Intersection(intersection) => {
                let members = intersection
                    .operands()
                    .map(|member| self.lower_type_expr(&member))
                    .collect::<Vec<_>>();
                TypeRef::Intersection(members)
            }
            TypeExpr::Function(function) => self.function_type(function),
            TypeExpr::Parenthesized(parenthesized) => match parenthesized.inner() {
                Some(inner) => return self.lower_type_expr(&inner),
                None => TypeRef::Unknown,
            },
            TypeExpr::Literal(_) => {
                // A negative numeric literal type keeps the `-` as its first
                // token (the parser models `let x: -1;` as a `LiteralType`
                // holding the sign and the literal), so the sign has to be
                // folded back in before the literal is interned.
                let tokens = tree::significant_tokens_mapped(ty.syntax(), start, Tok::from);
                let (negative, token) = match tokens.as_slice() {
                    [sign, literal, ..] if sign.kind == TokenKind::Minus => (true, *literal),
                    [literal, ..] => (false, *literal),
                    [] => return self.type_ref(range, TypeRef::Unknown),
                };
                match token.kind {
                    TokenKind::Number => {
                        parse_number(token.text).map_or(TypeRef::Unknown, |value| {
                            TypeRef::Literal(Lit::Number(if negative { -value } else { value }))
                        })
                    }
                    TokenKind::BigInt => {
                        bigint_digits(token.text).map_or(TypeRef::Unknown, |digits| {
                            TypeRef::Literal(Lit::BigInt(if negative {
                                format!("-{digits}").into()
                            } else {
                                digits
                            }))
                        })
                    }
                    // A type-position `-` only ever precedes a numeric literal
                    // (see `parse_type` in the syntax parser), so no other
                    // literal shape reaches here with a sign to fold in.
                    TokenKind::String if !negative => {
                        TypeRef::Literal(Lit::Str(unquote_string(token.text)))
                    }
                    TokenKind::Ident if !negative && token.text == "true" => {
                        TypeRef::Literal(Lit::Bool(true))
                    }
                    TokenKind::Ident if !negative && token.text == "false" => {
                        TypeRef::Literal(Lit::Bool(false))
                    }
                    _ => TypeRef::Unknown,
                }
            }
            TypeExpr::LiteralObject(literal) => self.type_literal(literal.syntax(), start),
            _ => TypeRef::Unknown,
        };
        let id = self.type_ref(range, lowered);
        self.leave();
        id
    }

    /// `(value: T) => R`: parameter types are the annotation children (the
    /// names are bare tokens); a `?` directly before the annotation marks the
    /// parameter optional, a `...` before the binding marks it a rest
    /// parameter; the last type child is the return type.
    fn function_type(&mut self, function: &FunctionType) -> TypeRef {
        let node = function.syntax();
        let range = function.range();
        let start = range.start();
        let mut params: Vec<TypeParam> = Vec::new();
        // Declared parameter names, parallel to `params`; an empty entry stays
        // for a binding this walk cannot name. They are presentation: the
        // annotations below are what the type core keeps.
        let mut param_names: Vec<Box<str>> = Vec::new();
        let mut pending_name: Option<Box<str>> = None;
        // Whether the next significant token starts a parameter slot (right
        // after `(` or `,`). A destructuring pattern starts with `{`/`[`, so
        // only a plain binding name is recorded.
        let mut at_slot_start = false;
        let mut last_token = None;
        // A `...` belongs to the binding that follows it (`...xs: T[]`), so it
        // is held until the next annotation, exactly like `callable_parts`.
        let mut pending_rest = false;
        for (child, child_range) in children_with_ranges(node, start) {
            match child {
                GreenElement::Token(token) => {
                    if token.kind().is_trivia() {
                        continue;
                    }
                    match token_kind(token) {
                        TokenKind::LParen | TokenKind::Comma => {
                            at_slot_start = true;
                            pending_name = None;
                            last_token = None;
                            continue;
                        }
                        TokenKind::Ellipsis => {
                            pending_rest = true;
                            last_token = Some(TokenKind::Ellipsis);
                            continue;
                        }
                        TokenKind::Ident if at_slot_start => {
                            pending_name = Some(Box::from(token.text()));
                            at_slot_start = false;
                        }
                        _ => at_slot_start = false,
                    }
                    last_token = Some(token_kind(token));
                }
                GreenElement::Node(child_node) => {
                    at_slot_start = false;
                    if child_node.kind() == SyntaxKind::TypeAnnotation {
                        let optional = last_token == Some(TokenKind::Question);
                        let ty = self
                            .type_annotation(&child_node, child_range.start())
                            .unwrap_or_else(|| self.type_ref(range, TypeRef::Unknown));
                        params.push(TypeParam {
                            ty,
                            optional,
                            rest: std::mem::take(&mut pending_rest),
                        });
                        param_names.push(pending_name.take().unwrap_or_default());
                        last_token = None;
                    }
                }
            }
        }
        let ret = function
            .return_type()
            .map(|ret| self.lower_type_expr(&ret))
            .unwrap_or_else(|| self.type_ref(range, TypeRef::Unknown));
        TypeRef::Function {
            params,
            param_names,
            ret,
        }
    }

    /// `{ x: number; run(): void }`: property and method signatures lower to
    /// an object type's properties; call/construct/index signatures stay
    /// unmodeled in v1. A call/construct/index signature sets
    /// [`TypeRef::Object::has_unmodeled_signature`], which is what keeps the
    /// callability verdict from claiming the literal has none (
    /// review).
    ///
    /// The literal's members are one typed-view sequence
    /// ([`MemberBody::member_declarations`]): the member table ([`MemberKind`])
    /// decides which nodes are members and what each one is, and
    /// [`MemberHead::cast`] reads the property/callable head facts (name,
    /// optional marker, annotation payload). This stage no longer walks the
    /// literal's direct children itself, so a member cannot be enumerated by
    /// one table and classified by another.
    ///
    /// A leading `readonly` on a property is its modifier here exactly as it is
    /// for an interface body (`{ readonly id: number }` declares `id`) and a
    /// member genuinely *named* `readonly` keeps its name
    /// (`{ readonly: number }`). Reading the first identifier instead made the
    /// inline annotation of `const c: { readonly id: number } = { id: 1 };`
    /// type `c` as `{ readonly: number }` and fabricated a 2322.
    fn type_literal(&mut self, node: &GreenNode, start: TextPosition) -> TypeRef {
        let mut props: Vec<(Option<Box<str>>, TypeRefId, bool)> = Vec::new();
        // A signature member is not a property. A call/construct signature is
        // not lowered at all, so the literal records its presence and the type is
        // answered as the recovery sentinel rather than as an object with no such
        // signature. An index signature *is* lowered, because
        // the reference spells it in the 2349/2351 elaboration.
        let mut call_signature = false;
        let mut construct_signature = false;
        let mut index_signatures: Vec<IndexSignatureRef> = Vec::new();
        let mut unmodeled_index_signature = false;
        let mut unmodeled_member = false;
        let members = MemberBody::cast(NodeRef::new(node, start))
            .map(|body| body.member_declarations().collect::<Vec<_>>())
            .unwrap_or_default();
        for member in members {
            let member_node = member.node();
            let member_range = member_node.range();
            let member_kind = member_node.syntax().kind();
            match member.kind() {
                MemberKind::Field if member_kind == SyntaxKind::TypePropertySignature => {
                    if is_readonly_modifier(&tree::direct_significant_tokens_mapped(
                        member_node.syntax(),
                        member_range.start(),
                        Tok::from,
                    )) {
                        unmodeled_member = true;
                    }
                    // The head owns the name/optional facts; when the head
                    // itself is not a declared property head (a recovered
                    // member the table still classifies as a field), the
                    // annotation payload is read from the view's public
                    // two-step annotation form so the type is lowered exactly
                    // where the head reader would have lowered it.
                    let head = MemberHead::cast(member_node.clone());
                    let payload = head
                        .as_ref()
                        .and_then(|head| head.type_annotation())
                        .or_else(|| annotation_payload(&member_node));
                    let ty = payload
                        .filter(|payload| TypeExpr::cast(payload.syntax()).is_some())
                        .map(|payload| self.lower_type_node(payload))
                        .unwrap_or_else(|| self.type_ref(member_range, TypeRef::Unknown));
                    props.push((
                        head.as_ref()
                            .map(|head| Box::<str>::from(head.name_value())),
                        ty,
                        head.as_ref().is_some_and(|head| head.optional()),
                    ));
                }
                MemberKind::Method | MemberKind::GetAccessor | MemberKind::SetAccessor
                    if matches!(
                        member_kind,
                        SyntaxKind::TypeMethodSignature | SyntaxKind::TypeAccessorSignature
                    ) =>
                {
                    // The reference prints a method as `m(): void`; this stage
                    // renders a function-typed property, so the literal is not
                    // spelled faithfully (see `unmodeled_member`).
                    unmodeled_member = true;
                    let name = MemberHead::cast(member_node.clone())
                        .map(|head| Box::<str>::from(head.name_value()));
                    let (params, _) = self.annotation_signature(member_node.clone());
                    let ret = child_type_exprs(member_node.syntax(), member_range.start())
                        .into_iter()
                        .last()
                        .map(|ret| self.lower_type_expr(&ret))
                        .unwrap_or_else(|| self.type_ref(member_range, TypeRef::Unknown));
                    if let Some(name) = name {
                        // A method signature's object type is unrenderable
                        // (`unmodeled_member`), so its names have no consumer.
                        let ty = self.type_ref(
                            member_range,
                            TypeRef::Function {
                                params,
                                param_names: Vec::new(),
                                ret,
                            },
                        );
                        props.push((Some(name), ty, false));
                    }
                }
                MemberKind::CallSignature if member_kind == SyntaxKind::TypeCallSignature => {
                    call_signature = true;
                }
                MemberKind::ConstructSignature
                    if member_kind == SyntaxKind::TypeConstructSignature =>
                {
                    construct_signature = true;
                }
                MemberKind::IndexSignature if member_kind == SyntaxKind::TypeIndexSignature => {
                    match self.index_signature(member_node.syntax(), member_range.start()) {
                        Some(signature) => index_signatures.push(signature),
                        None => unmodeled_index_signature = true,
                    }
                }
                _ => {}
            }
        }
        TypeRef::Object {
            props,
            call_signature,
            construct_signature,
            index_signatures,
            unmodeled_index_signature,
            unmodeled_member,
        }
    }

    /// One `[k: string]: number` index-signature member: its parameter name and
    /// the two annotations the parser keeps, the key's (`[k: string]`) then the
    /// value's (`: number`).
    ///
    /// The modifier, name and annotations are the index-signature view's
    /// ([`IndexSignatureDecl::cast`]): `readonly` is
    /// [`is_readonly`](IndexSignatureDecl::is_readonly), and the two
    /// annotations are [`type_annotations`](IndexSignatureDecl::type_annotations)
    /// in source order.
    ///
    /// `None` when a part is missing, which makes the whole literal fail closed —
    /// a message that spelled a member this reader did not see would be wrong.
    fn index_signature(
        &mut self,
        member: &GreenNode,
        start: TextPosition,
    ) -> Option<IndexSignatureRef> {
        let signature = IndexSignatureDecl::cast(NodeRef::new(member, start))?;
        let readonly = signature.is_readonly();
        // Only the **modifier** token is skipped, never a parameter that happens
        // to be named `readonly` (`{ readonly [readonly: string]: number }`):
        // the view reads the token after the `[` key bracket.
        let name = signature
            .name()
            .map(|token| Box::<str>::from(token.text()))?;
        let mut annotations = signature.type_annotations().filter_map(|annotation| {
            self.type_annotation(annotation.syntax(), annotation.range().start())
        });
        Some(IndexSignatureRef {
            name,
            key: annotations.next()?,
            value: annotations.next()?,
            readonly,
        })
    }

    /// A method/call/constructor signature's declared parameters
    /// (`{ m(a: number): void }`, `constructor(x: number, y = 1)`), in source
    /// order, with each parameter's declared **name**.
    ///
    /// The slot list is the typed parameter view's
    /// ([`ParamList`](crate::syntax::typed_ast::declarations::ParamList)): the
    /// list between the parens, split at commas outside nested groups, with each
    /// slot's declared name, `?`/`=` optionality, `...` rest marker and type
    /// payload. A decorator run at a slot's start belongs to that slot, so a
    /// decorated parameter is one parameter.
    ///
    /// Every structural slot is a parameter, exactly as the view that replaced
    /// the handwritten walk decided: a recovered slot with no binding
    /// and no name (`constructor(123)`) is still one unnamed parameter. The
    /// source wrote a slot, and counting it keeps the recovery contract stable.
    ///
    /// An unannotated slot (or one whose recovered annotation yields no type
    /// payload) keeps the recovery sentinel as its type, interned at the slot's
    /// own range; an annotated slot lowers its payload directly. That is the
    /// arena layout current `main` has, so the module's `TypeRefId` sequence and
    /// source map do not move.
    fn annotation_signature(&mut self, node: NodeRef) -> (Vec<TypeParam>, Vec<Box<str>>) {
        let Some(parameters) = MethodDecl::cast(node).and_then(|method| method.parameters()) else {
            return (Vec::new(), Vec::new());
        };
        let mut params: Vec<TypeParam> = Vec::new();
        let mut names: Vec<Box<str>> = Vec::new();
        for parameter in parameters.parameters() {
            let ty = match parameter.type_payload() {
                Some(payload) => self.lower_type_node(payload),
                None => self.type_ref(parameter.range(), TypeRef::Unknown),
            };
            params.push(TypeParam {
                ty,
                optional: parameter.is_optional(),
                rest: parameter.is_rest(),
            });
            names.push(
                parameter
                    .declared_name()
                    .map_or_else(Box::default, |name| name.text().into()),
            );
        }
        (params, names)
    }
}

// ------------------------------------------------------- small helpers

/// The subtree's first significant token with its absolute range.
fn first_token_of<'t>(node: &'t GreenNode, start: TextPosition) -> Option<Tok<'t>> {
    tree::direct_significant_tokens_mapped(node, start, Tok::from)
        .first()
        .copied()
}

/// The subtree's first significant token's text, when it is an identifier
/// (a binding or type-reference name).
fn first_identifier(node: &GreenNode, start: TextPosition) -> Box<str> {
    tree::direct_significant_tokens_mapped(node, start, Tok::from)
        .first()
        .filter(|token| token.kind == TokenKind::Ident)
        .map_or_else(Box::default, |token| token.text.into())
}

/// The first identifier token's text — the `const`/`let`/`var` keyword of a
/// declaration (all three share one CST kind).
fn first_word_token(node: &GreenNode, start: TextPosition) -> Option<&str> {
    tree::direct_significant_tokens_mapped(node, start, Tok::from)
        .iter()
        .find(|token| token.kind == TokenKind::Ident)
        .map(|token| token.text)
}

/// A member-access property name: the last direct identifier token (the name
/// after the dot).
fn member_name_token(node: &GreenNode, start: TextPosition) -> Option<&str> {
    tree::direct_significant_tokens_mapped(node, start, Tok::from)
        .iter()
        .rev()
        .find(|token| token.kind == TokenKind::Ident)
        .map(|token| token.text)
}

/// The literal expression's [`Expr`] shape by token.
fn literal_expr(token: Tok<'_>) -> Expr {
    match token.kind {
        TokenKind::Number => {
            parse_number(token.text).map_or(Expr::Error, |value| Expr::Lit(Lit::Number(value)))
        }
        TokenKind::BigInt => {
            bigint_digits(token.text).map_or(Expr::Error, |digits| Expr::Lit(Lit::BigInt(digits)))
        }
        TokenKind::String => Expr::Lit(Lit::Str(unquote_string(token.text))),
        TokenKind::Template => Expr::Template(Vec::new()),
        TokenKind::Regex => Expr::Lit(Lit::Regex),
        TokenKind::Ident => match token.text {
            "true" => Expr::Lit(Lit::Bool(true)),
            "false" => Expr::Lit(Lit::Bool(false)),
            "null" => Expr::Lit(Lit::Null),
            "undefined" => Expr::Lit(Lit::Undefined),
            "this" | "$$this" => Expr::This,
            _ => Expr::Name(token.text.into()),
        },
        _ => Expr::Error,
    }
}

/// The child type productions of a node, with absolute ranges.
fn child_type_exprs(node: &GreenNode, start: TextPosition) -> Vec<TypeExpr> {
    NodeRef::new(node, start)
        .children()
        .filter_map(TypeExpr::at)
        .collect()
}

/// A qualified type's dotted path (`A.B.C`), collected from its tokens.
fn type_path(node: &GreenNode, start: TextPosition) -> Box<str> {
    let parts = tree::direct_significant_tokens_mapped(node, start, Tok::from)
        .iter()
        .filter(|token| token.kind == TokenKind::Ident)
        .map(|token| token.text)
        .collect::<Vec<_>>();
    parts.join(".").into()
}

/// The top-level (depth-0) comma-separated slices of a token run.
fn top_level_slices<'t>(tokens: &'t [Tok<'t>]) -> Vec<&'t [Tok<'t>]> {
    let mut slices = Vec::new();
    let mut start = 0usize;
    let mut depth = 0usize;
    for (index, token) in tokens.iter().enumerate() {
        match token.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                depth = depth.saturating_sub(1)
            }
            TokenKind::Comma if depth == 0 => {
                slices.push(&tokens[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    slices.push(&tokens[start..]);
    slices
}

impl BodyLower {
    fn lower_object(&mut self, node: &GreenNode, start: TextPosition) -> Vec<ObjectMember> {
        let tokens = tree::significant_tokens_mapped(node, start, Tok::from);
        // Drop the object's own braces: everything between them is member
        // tokens at depth 0. The flattened walk still sees a nested member's
        // tokens ( member nodes changed the tree, not the token
        // sequence), which is why this lowering keeps its token read.
        let open = tokens
            .iter()
            .position(|token| token.kind == TokenKind::LBrace);
        let open = open.map_or(0, |index| index + 1);
        let closed = tokens
            .last()
            .is_some_and(|token| token.kind == TokenKind::RBrace);
        let end = if closed {
            tokens.len() - 1
        } else {
            tokens.len()
        };
        let interior = &tokens[open.min(end)..end];
        // An object-literal method is a structured `FunctionDeclaration`
        // member node, so a method that has one is
        // lowered through the shared callable walk: its parameters keep their
        // annotations and its return annotation is a real [`TypeRef`]. The
        // flattened token read below stays the fallback for the object literals
        // a *token* path lowers, which has no member nodes at all.
        let method_nodes = child_nodes(&children_with_ranges(node, start))
            .into_iter()
            .filter(|(child, _, _)| child.kind() == SyntaxKind::FunctionDeclaration)
            .collect::<Vec<_>>();
        let mut members = Vec::new();
        for slice in top_level_slices(interior) {
            if let Some(member) = self.object_member(slice, &method_nodes) {
                members.push(member);
            }
        }
        members
    }

    fn object_member(
        &mut self,
        member: &[Tok<'_>],
        method_nodes: &[ChildNode],
    ) -> Option<ObjectMember> {
        let first = member.first().cloned()?;
        let range = TextRange::new(
            first.range.start(),
            member
                .last()
                .copied()
                .map_or(first.range.end(), |token| token.range.end()),
        );
        // The parser's own member node decides what a **method** is: a
        // `FunctionDeclaration` child is lowered through the shared callable
        // walk, which keeps its parameter annotations and makes its return
        // annotation a real [`TypeRef`]. The token heuristics below cannot do
        // that — a return-type `:` sits at the member's own top level, so
        // `m(): number { … }` would otherwise be read as the `name: value`
        // property `m: (): number { … }` and the callable would never be seen.
        if let Some((method, method_start, _)) = method_nodes
            .iter()
            .find(|(_, _, node_range)| *node_range == range)
        {
            let head = accessor_head(first, member);
            let name = member_name(&member[head]);
            let name_range = member.get(head).map(|token| token.range);
            let (type_params, params, ret, body) =
                self.callable_parts(method, *method_start, range);
            let callable = Callable {
                is_async: first.text == "async",
                is_generator: callable_is_generator(method, *method_start),
                name: None,
                type_params: Some(type_params),
                params,
                ret,
                body,
            };
            let value = self.expr(range, Expr::Function(callable));
            return Some(ObjectMember {
                name,
                name_range,
                value,
                method: true,
                range,
            });
        }
        // A computed or spread member carries no static property name, but it
        // is still a member: the literal's property set is *open* because of
        // it, which the type stage has to know. Dropping the member here would
        // make `{ ...base }` look like `{}` and turn its missing-property
        // check into a false `2741` on code the reference accepts — namely when
        // the spread source supplies every required property. (When it does
        // not, the reference really does report 2741 and this stage stays
        // silent; that is a recorded loss, see `analysis::ty::diagnostics`.)
        // `name: None` is what marks the member.
        if first.is(TokenKind::LBracket) || first.is(TokenKind::Ellipsis) {
            let value = if first.is(TokenKind::Ellipsis) {
                self.token_value(&member[1..])
            } else {
                match top_level_colon(member) {
                    Some(separator) => self.token_value(&member[separator + 1..]),
                    None => self.error_expr(),
                }
            };
            return Some(ObjectMember {
                name: None,
                name_range: None,
                value,
                method: false,
                range,
            });
        }
        let head = accessor_head(first, member);
        let name = member_name(&member[head]);
        let name_range = member.get(head).map(|token| token.range);
        // A `name: value` member separates at its first top-level `:`
        // (conditional expressions keep their own `:`, so the scan skips
        // those); a method member separates at its parameter paren; a
        // single identifier is shorthand.
        match top_level_colon(member) {
            Some(separator) => {
                let value = self.token_value(&member[separator + 1..]);
                Some(ObjectMember {
                    name,
                    name_range,
                    value,
                    method: false,
                    range,
                })
            }
            None => {
                let paren = member
                    .iter()
                    .position(|token| token.kind == TokenKind::LParen);
                match paren {
                    Some(paren) if paren > head => {
                        // The token path has no member node: a callable reached
                        // here belongs to an object literal this stage lowers
                        // from tokens alone, so only the markers and the
                        // `return` statements are recoverable.
                        let (open_index, close_index) =
                            tree::group_span(member, paren, |token| token.kind);
                        let callable = Callable {
                            is_async: first.text == "async",
                            is_generator: member[..paren].iter().any(|token| token.text == "*"),
                            name: None,
                            type_params: None,
                            params: self.token_params(&member[open_index..close_index]),
                            ret: None,
                            body: self.method_returns(member, close_index + 1),
                        };
                        let value = self.expr(range, Expr::Function(callable));
                        Some(ObjectMember {
                            name,
                            name_range,
                            value,
                            method: true,
                            range,
                        })
                    }
                    // `{ v = default }` — the shorthand with a default. Its
                    // target is the name and its default runs only when the
                    // property is `undefined`, so the member folds to the
                    // assignment `v = default`. Without this branch the member
                    // is dropped entirely, which leaves the write invisible to
                    // `assignment_targets`.
                    _ if first.kind == TokenKind::Ident
                        && member
                            .get(head + 1)
                            .is_some_and(|token| token.kind == TokenKind::Eq) =>
                    {
                        let target = self.expr(first.range, Expr::Name(first.text.into()));
                        let default = self.token_value(&member[head + 2..]);
                        // The reference folds `{ v = default }` to the plain
                        // assignment `v = default`, so the synthetic node is a
                        // definite `=` write like any other.
                        let value = self.expr(
                            range,
                            Expr::Binary {
                                op: BinOp::Assign,
                                lhs: target,
                                rhs: default,
                            },
                        );
                        Some(ObjectMember {
                            name,
                            name_range,
                            value,
                            method: false,
                            range,
                        })
                    }
                    _ if member.len() == 1 && first.kind == TokenKind::Ident => {
                        let value = self.token_value(member);
                        Some(ObjectMember {
                            name,
                            name_range,
                            value,
                            method: false,
                            range,
                        })
                    }
                    // Every other no-colon token sequence is silently
                    // dropped. This is the branch that swallows shorthand
                    // defaults (`{ v = expr }`): the token sequence has three
                    // or more tokens (`v`, `=`, `expr…`) and no colon, so it
                    // does not match the single-identifier shorthand guard
                    // above and falls through to `None`. The same path is
                    // taken by an illegal expression-position `{ v = 1 }`
                    // object literal: the member is dropped, the literal's
                    // type becomes `{}`, and the type checker reports TS 2741
                    // (missing required property) at the binding site. The
                    // reference (DevEco 4.9.5 / TypeScript 4.9.5) instead
                    // reports a **syntax error** for the same input — a
                    // different recovery identity pinned in the test
                    // `illegal_expression_position_shorthand_default_recovers_as_2741`
                    // in `flow_narrowing.rs`. The shorthand-default
                    // assignment shapes the reference reports but this
                    // implementation silently ignores are registered as a
                    // family in
                    // `shorthand_default_assignment_shapes_are_silently_dropped`
                    // in the same test file.
                    _ => None,
                }
            }
        }
    }

    /// A method member's body: top-level `return` statements inside its
    /// braces, lowered with the token path (the lowering reads the body's
    /// tokens; `BlockStatement` structure is not consumed here).
    fn method_returns(&mut self, member: &[Tok<'_>], from: usize) -> Option<ExprId> {
        let mut depth = 0usize;
        let mut open = None;
        let mut index = from;
        while index < member.len() {
            match member[index].kind {
                TokenKind::LParen | TokenKind::LBracket => depth += 1,
                TokenKind::RParen | TokenKind::RBracket => depth = depth.saturating_sub(1),
                TokenKind::LBrace if depth == 0 => {
                    open = Some(index);
                    break;
                }
                _ => {}
            }
            index += 1;
        }
        let open = open?;
        let (open_index, close_index) = tree::group_span(member, open, |token| token.kind);
        let interior = &member[open_index..close_index];
        let mut returns = Vec::new();
        let mut position = 0usize;
        while position < interior.len() {
            let is_return =
                interior[position].kind == TokenKind::Ident && interior[position].text == "return";
            if !is_return {
                position += 1;
                continue;
            }
            let end = return_end(interior, position + 1);
            let value = interior
                .get(position + 1..end)
                .filter(|slice| !slice.is_empty())
                .map(|slice| self.token_value(slice));
            let range = interior
                .get(position + 1..end)
                .and_then(|slice| slice.first().map(|token| token.range))
                .unwrap_or(interior[position].range);
            returns.push(self.expr(range, Expr::Return(value)));
            position = end;
        }
        let range = TextRange::new(
            member[open].range.start(),
            member.get(close_index).map_or(
                TextRange::empty(
                    member
                        .last()
                        .copied()
                        .map_or(0u32.into(), |token| token.range.end()),
                )
                .end(),
                |token| token.range.end(),
            ),
        );
        Some(self.expr(range, Expr::Block(returns)))
    }

    /// The parameters of a callable this lowering reads from tokens (an
    /// object-literal method, or an arrow recovered from tokens): each
    /// top-level comma slice binds one name, and the shape markers are read
    /// from the slice's tokens — `...` leads it, `?` precedes the
    /// annotation's `:`, and `=` after that colon introduces the default
    /// initializer. Without a lowered annotation the parameter type stays
    /// unknown; only the markers are recoverable here.
    fn token_params(&mut self, params: &[Tok<'_>]) -> Vec<Param> {
        let mut pats = Vec::new();
        for slice in top_level_slices(params) {
            if slice.is_empty() {
                continue;
            }
            let first = slice.first().cloned();
            let name = slice
                .iter()
                .find(|token| matches!(token.kind, TokenKind::Ident | TokenKind::PrivateIdent))
                .map(|token| token.text.into());
            let range = first.map_or_else(
                || TextRange::empty(0u32.into()),
                |token| {
                    TextRange::new(
                        token.range.start(),
                        slice
                            .last()
                            .copied()
                            .map_or(token.range.end(), |last| last.range.end()),
                    )
                },
            );
            let rest = first.is_some_and(|token| token.kind == TokenKind::Ellipsis);
            let optional = slice
                .iter()
                .take_while(|token| token.kind != TokenKind::Colon)
                .any(|token| token.kind == TokenKind::Question);
            let default = slice.iter().any(|token| token.kind == TokenKind::Eq);
            pats.push(Param {
                pat: self.pat(
                    range,
                    Pat::Bind {
                        name,
                        ty: None,
                        mutable: true,
                    },
                ),
                optional,
                default,
                rest,
                // The token path reads a flattened slice: it sees that an `=`
                // was written but no expression node to lower, so the
                // initializer stays absent and the rule fails closed.
                initializer: None,
            });
        }
        pats
    }

    // --------------------------------------------- token path (property
    // values and method returns: the lowering reads the literal's flattened
    // tokens rather than the structured member nodes added)

    fn token_value(&mut self, tokens: &[Tok<'_>]) -> ExprId {
        if tokens.is_empty() {
            return self.error_expr();
        }
        if !self.enter() {
            return self.error_expr();
        }
        let mut pos = 0usize;
        let id = self.token_assign(tokens, &mut pos);
        self.leave();
        id
    }

    fn token_assign(&mut self, tokens: &[Tok<'_>], pos: &mut usize) -> ExprId {
        let lhs = self.token_cond(tokens, pos);
        let Some(token) = tokens.get(*pos).copied() else {
            return lhs;
        };
        let Some(op) = binary_operator((token.kind, token.text)).filter(|op| is_assignment_op(*op))
        else {
            return lhs;
        };
        *pos += 1;
        let rhs = self.token_assign(tokens, pos);
        self.expr(token.range, Expr::Binary { op, lhs, rhs })
    }

    fn token_cond(&mut self, tokens: &[Tok<'_>], pos: &mut usize) -> ExprId {
        let condition = self.token_binary(0, tokens, pos);
        let Some(token) = tokens
            .get(*pos)
            .copied()
            .filter(|token| token.kind == TokenKind::Question)
        else {
            return condition;
        };
        *pos += 1;
        let then = self.token_assign(tokens, pos);
        if tokens
            .get(*pos)
            .is_some_and(|token| token.kind == TokenKind::Colon)
        {
            *pos += 1;
        }
        let els = self.token_assign(tokens, pos);
        self.expr(
            token.range,
            Expr::Cond {
                cond: condition,
                then,
                els,
            },
        )
    }

    fn token_binary(&mut self, min_bp: u8, tokens: &[Tok<'_>], pos: &mut usize) -> ExprId {
        let mut lhs = self.token_unary(tokens, pos);
        while let Some(token) = tokens.get(*pos).copied() {
            let Some((left, right)) = binary_binding_power((token.kind, token.text)) else {
                break;
            };
            if left < min_bp {
                break;
            }
            *pos += 1;
            let rhs = self.token_binary(right, tokens, pos);
            let op = binary_operator((token.kind, token.text)).unwrap_or(BinOp::Assign);
            lhs = self.expr(token.range, Expr::Binary { op, lhs, rhs });
        }
        lhs
    }

    fn token_unary(&mut self, tokens: &[Tok<'_>], pos: &mut usize) -> ExprId {
        let Some(token) = tokens.get(*pos).copied() else {
            return self.error_expr();
        };
        if token.kind == TokenKind::Ident && token.text == "new" {
            *pos += 1;
            let callee = self.token_unary(tokens, pos);
            let mut args = Vec::new();
            if tokens
                .get(*pos)
                .is_some_and(|next| next.kind == TokenKind::LParen)
            {
                *pos += 1;
                args = self.token_args(tokens, pos);
            }
            return self.expr(
                token.range,
                Expr::New {
                    callee,
                    args,
                    // The token fallback does not parse a type-argument list at
                    // a call or `new` site (it drops the call site's too), so a
                    // recovered body keeps the fail-closed answer: no explicit
                    // list, no 2558 relation.
                    type_args: Vec::new(),
                },
            );
        }
        if let Some(op) = unary_operator((token.kind, token.text)) {
            *pos += 1;
            let operand = self.token_unary(tokens, pos);
            return self.expr(token.range, Expr::Unary { op, operand });
        }
        self.token_postfix(tokens, pos)
    }

    fn token_postfix(&mut self, tokens: &[Tok<'_>], pos: &mut usize) -> ExprId {
        let mut lhs = self.token_primary(tokens, pos);
        while let Some(token) = tokens.get(*pos).copied() {
            match token.kind {
                TokenKind::Dot | TokenKind::QuestionDot => {
                    *pos += 1;
                    let name = tokens
                        .get(*pos)
                        .filter(|next| {
                            matches!(next.kind, TokenKind::Ident | TokenKind::PrivateIdent)
                        })
                        .map(|token| token.text.into());
                    if name.is_some() {
                        *pos += 1;
                    }
                    lhs = self.expr(
                        token.range,
                        Expr::Member {
                            object: lhs,
                            name,
                            optional: token.kind == TokenKind::QuestionDot,
                        },
                    );
                }
                TokenKind::LBracket => {
                    *pos += 1;
                    let index = self.token_assign(tokens, pos);
                    if tokens
                        .get(*pos)
                        .is_some_and(|next| next.kind == TokenKind::RBracket)
                    {
                        *pos += 1;
                    }
                    lhs = self.expr(
                        token.range,
                        Expr::Element {
                            object: lhs,
                            index,
                            optional: false,
                        },
                    );
                }
                TokenKind::LParen => {
                    *pos += 1;
                    let args = self.token_args(tokens, pos);
                    lhs = self.expr(
                        token.range,
                        Expr::Call {
                            callee: lhs,
                            args,
                            type_args: Vec::new(),
                        },
                    );
                }
                TokenKind::Exclamation => {
                    *pos += 1;
                    lhs = self.expr(token.range, Expr::Paren(lhs));
                }
                TokenKind::PlusPlus | TokenKind::MinusMinus => {
                    *pos += 1;
                    lhs = self.expr(
                        token.range,
                        Expr::Unary {
                            op: UnaryOp::IncDec,
                            operand: lhs,
                        },
                    );
                }
                TokenKind::TemplateHead | TokenKind::Template => {
                    self.skip_template(tokens, pos);
                    lhs = self.expr(token.range, Expr::TaggedTemplate(None));
                }
                _ => break,
            }
        }
        lhs
    }

    fn token_args(&mut self, tokens: &[Tok<'_>], pos: &mut usize) -> Vec<ExprId> {
        let mut args = Vec::new();
        loop {
            match tokens.get(*pos).map(|token| token.kind) {
                Some(TokenKind::RParen) => {
                    *pos += 1;
                    break;
                }
                None => break,
                _ => {}
            }
            let spread = tokens
                .get(*pos)
                .copied()
                .filter(|token| token.kind == TokenKind::Ellipsis);
            if let Some(spread) = spread {
                *pos += 1;
                let operand = self.token_assign(tokens, pos);
                args.push(self.expr(spread.range, Expr::Spread(Some(operand))));
            } else {
                args.push(self.token_assign(tokens, pos));
            }
            if tokens
                .get(*pos)
                .is_some_and(|next| next.kind == TokenKind::Comma)
            {
                *pos += 1;
            }
        }
        args
    }

    fn token_primary(&mut self, tokens: &[Tok<'_>], pos: &mut usize) -> ExprId {
        let Some(token) = tokens.get(*pos).copied() else {
            return self.error_expr();
        };
        match token.kind {
            TokenKind::Number
            | TokenKind::BigInt
            | TokenKind::String
            | TokenKind::Template
            | TokenKind::Regex => {
                *pos += 1;
                self.expr(token.range, literal_expr(token))
            }
            TokenKind::TemplateHead => {
                *pos += 1;
                self.skip_template(tokens, pos);
                self.expr(token.range, Expr::Template(Vec::new()))
            }
            TokenKind::Ident => match token.text {
                "true" | "false" | "null" | "undefined" | "this" | "$$this" => {
                    *pos += 1;
                    self.expr(token.range, literal_expr(token))
                }
                "yield" => {
                    *pos += 1;
                    self.expr(token.range, Expr::Yield(None))
                }
                _ => {
                    *pos += 1;
                    if tokens
                        .get(*pos)
                        .is_some_and(|next| next.kind == TokenKind::Arrow)
                    {
                        // A paren-less arrow in value position. An `async x =>`
                        // prefix is not consumed by this recovery path, so it
                        // cannot be mistaken for a synchronous callable.
                        *pos += 1;
                        let param = self.pat(
                            token.range,
                            Pat::Bind {
                                name: Some(token.text.into()),
                                ty: None,
                                mutable: true,
                            },
                        );
                        let body = self.arrow_body(tokens, pos);
                        return self.expr(
                            token.range,
                            Expr::Arrow(Callable {
                                is_async: false,
                                is_generator: false,
                                name: None,
                                type_params: None,
                                params: vec![Param::plain(param)],
                                ret: None,
                                body,
                            }),
                        );
                    }
                    self.expr(token.range, Expr::Name(token.text.into()))
                }
            },
            TokenKind::LParen => {
                *pos += 1;
                let (open_index, close_index) =
                    tree::group_span(tokens, *pos - 1, |token| token.kind);
                let inner = tokens.get(open_index..close_index).unwrap_or(&[]);
                *pos = (close_index + 1).min(tokens.len());
                if tokens
                    .get(*pos)
                    .is_some_and(|next| next.kind == TokenKind::Arrow)
                {
                    // Arrow with parenthesized parameters. This path starts
                    // at `(` itself; an `async (` prefix remains a recovered
                    // name/call, never a synchronous arrow.
                    *pos += 1;
                    let params = self.token_params(inner);
                    let body = self.arrow_body(tokens, pos);
                    return self.expr(
                        token.range,
                        Expr::Arrow(Callable {
                            is_async: false,
                            is_generator: false,
                            name: None,
                            type_params: None,
                            params,
                            ret: None,
                            body,
                        }),
                    );
                }
                let inner = self.token_value(inner);
                self.expr(token.range, Expr::Paren(inner))
            }
            TokenKind::LBrace => {
                *pos += 1;
                let (open_index, close_index) =
                    tree::group_span(tokens, *pos - 1, |token| token.kind);
                let interior = tokens.get(open_index..close_index).unwrap_or(&[]);
                *pos = (close_index + 1).min(tokens.len());
                let mut members = Vec::new();
                for slice in top_level_slices(interior) {
                    if let Some(member) = self.object_member(slice, &[]) {
                        members.push(member);
                    }
                }
                self.expr(token.range, Expr::Object(members))
            }
            TokenKind::LBracket => {
                *pos += 1;
                let (open_index, close_index) =
                    tree::group_span(tokens, *pos - 1, |token| token.kind);
                let interior = tokens.get(open_index..close_index).unwrap_or(&[]);
                *pos = (close_index + 1).min(tokens.len());
                let mut elements = Vec::new();
                for slice in top_level_slices(interior) {
                    if slice.is_empty() {
                        continue;
                    }
                    elements.push(self.token_value(slice));
                }
                self.expr(token.range, Expr::Array(elements))
            }
            _ => {
                *pos += 1;
                self.error_expr()
            }
        }
    }

    fn arrow_body(&mut self, tokens: &[Tok<'_>], pos: &mut usize) -> Option<ExprId> {
        if tokens
            .get(*pos)
            .is_some_and(|next| next.kind == TokenKind::LBrace)
        {
            // Block bodies lower nothing in v1 (the CST records them for
            // statement lowering in a normal body only).
            *pos += 1;
            let (_, close_index) = tree::group_span(tokens, *pos - 1, |token| token.kind);
            *pos = (close_index + 1).min(tokens.len());
            None
        } else {
            Some(self.token_assign(tokens, pos))
        }
    }

    fn skip_template(&self, tokens: &[Tok<'_>], pos: &mut usize) {
        while let Some(token) = tokens.get(*pos) {
            let kind = token.kind;
            *pos += 1;
            if matches!(kind, TokenKind::TemplateTail) {
                break;
            }
        }
    }
}

/// The end of a `return` statement's expression inside a token run: the first
/// `;` (consumed), a closing delimiter at depth 0 (left for the enclosing
/// structure), or the next top-level `return`.
fn return_end(tokens: &[Tok<'_>], from: usize) -> usize {
    let mut depth = 0usize;
    let mut index = from;
    while index < tokens.len() {
        match tokens[index].kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                if depth == 0 {
                    return index;
                }
                depth -= 1;
            }
            TokenKind::Semi if depth == 0 => return index + 1,
            TokenKind::Ident if depth == 0 && tokens[index].text == "return" => return index,
            _ => {}
        }
        index += 1;
    }
    tokens.len()
}

/// The index of a member's top-level `:` separator, skipping the `:`s of
/// conditional expressions (each `?` opens one).
fn top_level_colon(member: &[Tok<'_>]) -> Option<usize> {
    let mut depth = 0usize;
    let mut open_questions = 0usize;
    for (index, token) in member.iter().enumerate() {
        match token.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                depth = depth.saturating_sub(1)
            }
            TokenKind::Question | TokenKind::QuestionDot if depth == 0 => open_questions += 1,
            TokenKind::Colon if depth == 0 => {
                if open_questions > 0 {
                    open_questions -= 1;
                } else {
                    return Some(index);
                }
            }
            _ => {}
        }
    }
    None
}

/// Every direct child expression of one HIR expression, in evaluation order.
///
/// This is the **complete** traversal of the expression-to-expression edges the
/// [`Expr`] variants record, shared by the body walker that relates expressions
/// (`analysis::ty::diagnostics`) and by inference's own subtree scans, so the
/// two can never disagree about what a subexpression is. A consumer that owns a
/// variant structurally still matches it before consulting this (the walker
/// does), but a scan that must see every occurrence in a subtree can rely on it.
///
/// What is *not* here is anything that is not an `Expr` edge of the variant: a
/// binding pattern's own default initializer (`({ v = 1 } = o)`) and a
/// parameter's default value are reached through the pattern/parameter, not
/// through `Expr::Object`/`Expr::Decl`, and a `TypeRef` is not an expression.
pub fn child_exprs(expr: &Expr) -> Vec<ExprId> {
    let mut out = Vec::new();
    match expr {
        Expr::Error
        | Expr::Lit(_)
        | Expr::Name(_)
        | Expr::This
        | Expr::Empty
        | Expr::Component { .. } => {}
        Expr::Assign { target, value } => {
            out.push(*target);
            out.push(*value);
        }
        Expr::Array(elements) => out.extend(elements.iter().copied()),
        Expr::Object(members) => out.extend(members.iter().map(|member| member.value)),
        Expr::Call { callee, args, .. } => {
            out.push(*callee);
            out.extend(args.iter().copied());
        }
        Expr::Arrow(callable) | Expr::Function(callable) => {
            out.extend(callable.body.iter().copied());
        }
        Expr::Block(statements) => out.extend(statements.iter().copied()),
        Expr::Decl { declarators, .. } => {
            out.extend(declarators.iter().filter_map(|decl| decl.initializer));
        }
        Expr::Return(value) => out.extend(value.iter().copied()),
        Expr::Paren(inner) => out.push(*inner),
        Expr::Member { object, .. } | Expr::Element { object, .. } => out.push(*object),
        Expr::New { callee, args, .. } => {
            out.push(*callee);
            out.extend(args.iter().copied());
        }
        Expr::Unary { operand, .. } => out.push(*operand),
        Expr::Binary { lhs, rhs, .. } => {
            out.push(*lhs);
            out.push(*rhs);
        }
        Expr::Cond { cond, then, els } => {
            out.push(*cond);
            out.push(*then);
            out.push(*els);
        }
        Expr::Seq(items) | Expr::Template(items) => out.extend(items.iter().copied()),
        Expr::TaggedTemplate(item)
        | Expr::Spread(item)
        | Expr::Throw(item)
        | Expr::Labeled(item)
        | Expr::Yield(item) => out.extend(item.iter().copied()),
        Expr::Assert { inner, .. } => out.push(*inner),
        Expr::If { cond, branches } => {
            out.push(*cond);
            out.extend(branches.iter().copied());
        }
        Expr::While { cond, body } => {
            out.extend(cond.iter().copied());
            out.extend(body.iter().copied());
        }
        Expr::DoWhile { body, cond } => {
            out.extend(body.iter().copied());
            out.extend(cond.iter().copied());
        }
        Expr::For {
            init,
            cond,
            update,
            body,
        } => {
            out.extend(init.iter().copied());
            out.extend(cond.iter().copied());
            out.extend(update.iter().copied());
            out.extend(body.iter().copied());
        }
        Expr::ForIn {
            head,
            iterable,
            body,
        } => {
            out.extend(head.iter().copied());
            out.extend(iterable.iter().copied());
            out.extend(body.iter().copied());
        }
        Expr::Try {
            block,
            catch_block,
            finally_block,
            ..
        } => {
            out.extend(block.iter().copied());
            out.extend(catch_block.iter().copied());
            out.extend(finally_block.iter().copied());
        }
        Expr::Switch {
            discriminant,
            cases,
        } => {
            out.extend(discriminant.iter().copied());
            for case in cases {
                out.extend(case.expr.iter().copied());
                out.extend(case.body.iter().copied());
            }
        }
        Expr::With { cond, body } => {
            out.extend(cond.iter().copied());
            out.extend(body.iter().copied());
        }
    }
    out
}

#[cfg(test)]
mod declaration_head_tests {
    use super::*;
    use crate::syntax::{ParseConfig, parse_with_config};

    fn declarations(source: &str, kind: SyntaxKind) -> Vec<(GreenNode, TextPosition)> {
        let parsed = parse_with_config(source, ParseConfig::arkts());
        let mut offset = TextPosition::default();
        let mut out = Vec::new();
        for child in parsed.green.children() {
            let start = offset;
            offset += child.text_len();
            if let GreenElement::Node(node) = child
                && node.kind() == kind
            {
                out.push((node, start));
            }
        }
        out
    }

    /// One signature slot as the pre-migration token walk read it, frozen so
    /// the typed slot list is measured against the old answer instead of
    /// against itself. Only the structure a lowered parameter is built from is
    /// recorded: the name, the optional/rest markers and the annotation the slot
    /// attached.
    #[derive(Debug, PartialEq, Eq)]
    struct LegacySlot {
        name: String,
        optional: bool,
        rest: bool,
        annotation: Option<TextRange>,
    }

    /// The walk this module owned before it projected
    /// [`ParamList`](crate::syntax::typed_ast::declarations::ParamList): a
    /// paren-depth run over the member's direct children, where a binding or a
    /// bare identifier starts a slot and a later one at the same depth is
    /// swallowed by the slot it follows.
    fn legacy_slots(node: &GreenNode, start: TextPosition) -> Vec<LegacySlot> {
        let mut slots: Vec<LegacySlot> = Vec::new();
        let mut pending_rest = false;
        let mut depth = 0usize;
        let mut in_slot = false;
        for (child, child_range) in children_with_ranges(node, start) {
            match child {
                GreenElement::Token(token) => match token_kind(token) {
                    TokenKind::LParen => depth += 1,
                    TokenKind::RParen => {
                        depth = depth.saturating_sub(1);
                        in_slot = false;
                    }
                    TokenKind::Ellipsis if depth > 0 => pending_rest = true,
                    TokenKind::Question | TokenKind::Eq if depth > 0 => {
                        if let Some(last) = slots.last_mut() {
                            last.optional = true;
                        }
                    }
                    TokenKind::Ident
                        if depth > 0 && !in_slot && !is_parameter_word(token.text()) =>
                    {
                        slots.push(LegacySlot {
                            name: token.text().to_string(),
                            optional: false,
                            rest: std::mem::take(&mut pending_rest),
                            annotation: None,
                        });
                        in_slot = true;
                    }
                    TokenKind::Comma if depth > 0 => in_slot = false,
                    _ => {}
                },
                GreenElement::Node(annotation)
                    if depth > 0 && annotation.kind() == SyntaxKind::TypeAnnotation =>
                {
                    if in_slot && let Some(last) = slots.last_mut() {
                        last.annotation = Some(child_range);
                    }
                }
                GreenElement::Node(binding) if depth > 0 && is_binding_node(binding.kind()) => {
                    if !in_slot {
                        slots.push(LegacySlot {
                            name: first_identifier(&binding, child_range.start()).to_string(),
                            optional: false,
                            rest: std::mem::take(&mut pending_rest),
                            annotation: None,
                        });
                        in_slot = true;
                    }
                }
                GreenElement::Node(_) => {}
            }
        }
        slots
    }

    fn is_parameter_word(text: &str) -> bool {
        matches!(
            text,
            "public" | "private" | "protected" | "readonly" | "override"
        )
    }

    fn is_binding_node(kind: SyntaxKind) -> bool {
        matches!(
            kind,
            SyntaxKind::BindingIdentifier
                | SyntaxKind::ObjectBindingPattern
                | SyntaxKind::ArrayBindingPattern
        )
    }

    /// The typed projection: the same fields, read from
    /// [`ParamList`](crate::syntax::typed_ast::declarations::ParamList) and its
    /// [`Parameter`](crate::syntax::typed_ast::declarations::Parameter) slots.
    fn typed_slots(node: &NodeRef) -> Vec<LegacySlot> {
        let Some(parameters) = MethodDecl::cast(node.clone()).and_then(|m| m.parameters()) else {
            return Vec::new();
        };
        parameters
            .parameters()
            .map(|parameter| LegacySlot {
                name: parameter
                    .name()
                    .map_or_else(String::new, |name| name.text().to_string()),
                optional: parameter.is_optional(),
                rest: parameter.is_rest(),
                annotation: parameter
                    .type_annotation()
                    .map(|annotation| annotation.range()),
            })
            .collect()
    }

    /// Every callable member of `source`, in source order.
    fn callables(source: &str) -> Vec<(GreenNode, TextPosition)> {
        fn walk(node: &GreenNode, out: &mut Vec<(GreenNode, TextPosition)>) {
            let mut offset = TextPosition::default();
            for child in node.children() {
                let start = offset;
                offset += child.text_len();
                if let GreenElement::Node(child_node) = child {
                    if MethodDecl::cast(NodeRef::new(&child_node, start)).is_some() {
                        out.push((child_node, start));
                    } else {
                        walk(&child_node, out);
                    }
                }
            }
        }
        let parsed = parse_with_config(source, ParseConfig::arkts());
        let mut out = Vec::new();
        walk(&parsed.green, &mut out);
        out
    }

    /// Well-formed parameter lists: the typed slot list and the frozen walk agree
    /// slot for slot, including the annotation each slot attached (which is what
    /// a lowered parameter type is read from).
    ///
    /// Covers a plain annotated list, an unannotated slot, a default, an
    /// optional marker, rest, parameter-property modifiers, destructuring, a
    /// function-typed parameter with its own list, a parenthesised default, a
    /// nested type literal, `this`, Unicode, CRLF and a truncated list.
    #[test]
    fn signature_slots_match_the_frozen_walk_on_well_formed_lists() {
        for source in [
            "class A { constructor(x: number) {} }",
            "class A { constructor(x) {} }",
            "class A { constructor() {} }",
            "class A { constructor(x: number, y: string) {} }",
            "class A { constructor(x?: number) {} }",
            "class A { constructor(x: number = 1) {} }",
            "class A { constructor(...xs: number[]) {} }",
            "class A { constructor(x: number, ...rest: string[]) {} }",
            "class A { constructor(private x: number, readonly y?: string) {} }",
            "class A { constructor({ x, y }: Point) {} }",
            "class A { constructor([a, b]: number[]) {} }",
            "class A { constructor(callback: (a: number, b: number) => void) {} }",
            "class A { constructor(cb = (a, b) => a) {} }",
            "class A { constructor(x = f(1, 2), y: number) {} }",
            "class A { constructor(x: { a: number, b: string }) {} }",
            "class A { constructor(this: A, a: number) {} }",
            "class A { constructor(值: number) {} }",
            "class A { constructor(\r\n  x: number,\r\n  y?: string\r\n) {} }",
            "class A { constructor(x: number, y = 1) {} }",
            "class A { m<T>(a: T): T { return a } }",
            "class A { m(a: number): void; }",
            "class A { m(a?: number, b = 1) {} }",
            "class A { m(a: number }",
            "interface I { m(a: number, b?: string): void; }",
        ] {
            let members = callables(source);
            assert_eq!(members.len(), 1, "{source}");
            let (node, start) = &members[0];
            assert_eq!(
                typed_slots(&NodeRef::new(node, *start)),
                legacy_slots(node, *start),
                "{source}"
            );
        }
    }

    /// The migration's one intended surface change: a parameter decorator run is
    /// part of the slot it precedes.
    ///
    /// The frozen walk read the decorator's own name as a parameter, so
    /// `constructor(@Dec() x: number)` declared **two** parameters and a
    /// single-argument `new A(1)` relation demanded the decorator as an
    /// argument. The typed slot list starts the slot at the decorator and names
    /// the binding, so the list is the source's one parameter. The legacy answer
    /// is asserted beside it to keep the difference recorded rather than
    /// re-derived.
    #[test]
    fn a_parameter_decorator_belongs_to_its_slot() {
        let source = "class A { constructor(@Dec(1, 2) x: number, y = 1) {} }";
        let (node, start) = callables(source).pop().expect("the constructor");
        assert_eq!(
            legacy_slots(&node, start)
                .into_iter()
                .map(|slot| slot.name)
                .collect::<Vec<_>>(),
            ["Dec", "x", "y"],
            "the frozen walk counted the decorator as a parameter"
        );
        assert_eq!(
            typed_slots(&NodeRef::new(&node, start))
                .into_iter()
                .map(|slot| slot.name)
                .collect::<Vec<_>>(),
            ["x", "y"]
        );
    }

    /// A decorator **argument** is not a parameter marker.
    ///
    /// The parser keeps a decorator's argument list as flat tokens of the
    /// callable node, so the frozen walk read `@Dec(a = 1)`'s `=` and
    /// `@Dec(...xs)`'s `...` as the slot's own optional/rest marker — the typed
    /// slot list reads them after the decorator prefix. The two answers are
    /// pinned together so the intended difference stays recorded: the parameter
    /// is required either way the source spells the decorator.
    #[test]
    fn a_decorator_argument_is_not_a_parameter_marker() {
        for (source, rest, optional) in [
            (
                "class A { constructor(@Dec(...xs) value: number) {} }",
                false,
                false,
            ),
            (
                "class A { constructor(@Dec(a = 1) value: number) {} }",
                false,
                false,
            ),
            (
                "class A { constructor(@Dec(cond ? 1 : 2) value: number) {} }",
                false,
                false,
            ),
            (
                "class A { constructor(@Dec(a = 1) value?: number) {} }",
                false,
                true,
            ),
            (
                "class A { constructor(@Dec(a = 1) ...values: number[]) {} }",
                true,
                false,
            ),
            ("class A { constructor(...rest: number[]) {} }", true, false),
            ("class A { constructor(value?: number) {} }", false, true),
            ("class A { constructor(value = 1) {} }", false, true),
        ] {
            let (node, start) = callables(source).pop().expect("the constructor");
            let typed = typed_slots(&NodeRef::new(&node, start));
            assert_eq!(typed.len(), 1, "{source}");
            assert_eq!(
                (typed[0].rest, typed[0].optional),
                (rest, optional),
                "{source}"
            );
        }
        // The frozen walk on the `...` argument shape: a phantom `Dec` slot and
        // the `value` slot marked rest. Both are the difference this fix
        // records, not a second contract.
        let (node, start) = callables("class A { constructor(@Dec(...xs) value: number) {} }")
            .pop()
            .expect("the constructor");
        let legacy = legacy_slots(&node, start);
        assert_eq!(
            legacy
                .iter()
                .map(|slot| slot.name.as_str())
                .collect::<Vec<_>>(),
            ["Dec", "value"]
        );
        assert!(legacy[1].rest);
    }

    /// Recovered parameter lists have no structural slot boundary to agree on.
    ///
    /// A missing comma leaves two bindings in one slot: the frozen walk attached
    /// the **last** annotation it saw to the one slot it kept, the declared-
    /// signature lowering keeps the slot's first annotation. A junk token where
    /// a binding belongs (`constructor(123)`) is a slot the source wrote; the
    /// frozen walk never started it, the slot list reports it unnamed. Both
    /// answers come from the same structural slot list, and the difference is
    /// pinned here so a recovery change has to update this test.
    #[test]
    fn a_recovered_list_reports_the_slot_the_source_wrote() {
        let recovered = "class A { constructor(a: number b: string) {} }";
        let (node, start) = callables(recovered).pop().expect("the constructor");
        let legacy = legacy_slots(&node, start);
        let typed = typed_slots(&NodeRef::new(&node, start));
        assert_eq!(legacy.len(), 1);
        assert_eq!(typed.len(), 1);
        assert_eq!(legacy[0].name, typed[0].name);
        assert_ne!(
            legacy[0].annotation, typed[0].annotation,
            "the frozen walk kept the last annotation, the slot list the first"
        );

        let junk = "class A { constructor(123) {} }";
        let (node, start) = callables(junk).pop().expect("the constructor");
        assert!(legacy_slots(&node, start).is_empty());
        assert_eq!(
            typed_slots(&NodeRef::new(&node, start)).len(),
            1,
            "the slot list reports the group the source wrote"
        );
        let mut module = BodyLower::default();
        let (params, names) = module.annotation_signature(NodeRef::new(&node, start));
        assert_eq!(
            params.len(),
            1,
            "the recovered slot is one unnamed parameter"
        );
        assert_eq!(names.len(), 1);
        assert!(names[0].is_empty(), "the slot declares no name");
    }

    /// The reference's declared parameter-slot count and names for valid and
    /// recovered junk lists.
    ///
    /// Measured with the compiler identity the committed callable baseline pins
    /// (`typescript@4.9.5`, `compilerSha256 2e78d8d8…`): `ts.createSourceFile`
    /// then `ConstructorDeclaration.parameters` — one slot per parameter node.
    /// A junk token where a binding belongs is one unnamed parameter in the
    /// reference too, so the slot list's answer is the reference's arity, not a
    /// recovery invention of this lowering. The missing-comma shape
    /// (`constructor(a: number b: string)`) is deliberately **not** in this
    /// table: §21 registers it as a difference (one comma-less slot here, two
    /// recovered parameters in the reference).
    #[test]
    fn recovered_junk_slots_keep_the_reference_arity() {
        for (source, arity, names) in [
            ("class A { constructor() {} }", 0, vec![]),
            ("class A { constructor(x: number) {} }", 1, vec!["x"]),
            (
                "class A { constructor(x: number, y?: string) {} }",
                2,
                vec!["x", "y"],
            ),
            ("class A { constructor(...xs: number[]) {} }", 1, vec!["xs"]),
            ("class A { constructor(x = 1) {} }", 1, vec!["x"]),
            ("class A { constructor(123) {} }", 1, vec![""]),
            ("class A { constructor(= 1) {} }", 1, vec![""]),
            ("class A { constructor(123, 456) {} }", 2, vec!["", ""]),
            (
                "class A { constructor(123, a: number) {} }",
                2,
                vec!["", "a"],
            ),
            (
                "class A { constructor(a: number, 123) {} }",
                2,
                vec!["a", ""],
            ),
        ] {
            let (node, start) = callables(source).pop().expect("the constructor");
            let slots = typed_slots(&NodeRef::new(&node, start));
            let got = slots
                .iter()
                .map(|slot| slot.name.clone())
                .collect::<Vec<_>>();
            assert_eq!(slots.len(), arity, "{source}: declared arity");
            assert_eq!(got, names, "{source}: declared names");
        }
    }

    #[test]
    fn bodyless_heritage_still_follows_a_plain_base() {
        let source = "class Derived extends Base";
        let (node, start) = declarations(source, SyntaxKind::ClassDeclaration)
            .pop()
            .expect("the bodyless declaration");
        assert_eq!(heritage_of(&node, start), Heritage::Named("Base".into()));

        let qualified = "class Derived extends A.B";
        let (node, start) = declarations(qualified, SyntaxKind::ClassDeclaration)
            .pop()
            .expect("the bodyless declaration");
        assert_eq!(heritage_of(&node, start), Heritage::Unresolved);

        let absent = "class Derived";
        let (node, start) = declarations(absent, SyntaxKind::ClassDeclaration)
            .pop()
            .expect("the bodyless declaration");
        assert_eq!(heritage_of(&node, start), Heritage::None);
    }

    #[test]
    fn spaced_type_parameters_reach_the_constructor_substitution() {
        for source in [
            "class Box <T> { constructor(v: T) {} }",
            "class Box/*c*/<T> { constructor(v: T) {} }",
            "struct Box <T> { value!: T }",
        ] {
            let (node, start) = declarations(
                source,
                if source.starts_with("struct") {
                    SyntaxKind::StructDeclaration
                } else {
                    SyntaxKind::ClassDeclaration
                },
            )
            .pop()
            .expect("the declaration");
            assert_eq!(
                class_type_parameter_decls(&node, start)
                    .into_iter()
                    .map(|decl| decl.name.to_string())
                    .collect::<Vec<_>>(),
                ["T"],
                "{source}"
            );
        }
    }

    /// A def whose lowered root names no source position (the recovery
    /// `Expr::Error` sentinel, or a truncated arena) cannot be hashed or
    /// rebased: the memo's fail-closed branches read these `None`s (
    ///  §3).
    #[test]
    fn a_root_without_a_source_range_fails_closed() {
        let map = BodyMap {
            defs: vec![DefWithBody {
                owner: BodyOwner::Module,
                body: Body {
                    root_expr: Some(ExprId::from_index(0)),
                    ..Body::default()
                },
                source_map: BodySourceMap::default(),
                span: TextRange::empty(0u32.into()),
            }],
            ..BodyMap::default()
        };
        assert!(map.def_body_span(0).is_none());
        assert!(map.body_digest_at(0, "").is_none());
        assert!(map.shell_digest("").is_none());
    }

    /// Two defs claiming overlapping body text, or a body outside its own
    /// declaration, are malformed maps the builder cannot produce; the digest
    /// still refuses them rather than segmenting one body into another.
    #[test]
    fn an_overlapping_or_out_of_span_body_fails_closed() {
        let def = |range: TextRange, span: TextRange| DefWithBody {
            owner: BodyOwner::Module,
            body: Body {
                root_expr: Some(ExprId::from_index(0)),
                ..Body::default()
            },
            source_map: BodySourceMap {
                expr_ranges: vec![range],
                ..BodySourceMap::default()
            },
            span,
        };
        let overlapping = BodyMap {
            defs: vec![
                def(
                    TextRange::new(10u32.into(), 20u32.into()),
                    TextRange::new(0u32.into(), 30u32.into()),
                ),
                def(
                    TextRange::new(15u32.into(), 25u32.into()),
                    TextRange::new(12u32.into(), 40u32.into()),
                ),
            ],
            ..BodyMap::default()
        };
        let text = "0123456789012345678901234567890123456789";
        assert!(overlapping.shell_digest(text).is_none());

        let outside = BodyMap {
            defs: vec![def(
                TextRange::new(10u32.into(), 20u32.into()),
                TextRange::new(0u32.into(), 12u32.into()),
            )],
            ..BodyMap::default()
        };
        assert!(outside.shell_digest(text).is_none());
        assert!(outside.def_body_span(0).is_none());
    }
}

///  slice A: the member surface and the declared signature slots are typed
/// views. The walks current `main` used are frozen here verbatim so the
/// projection is measured against the answers it replaces — including the ids
/// and ranges it must not move — instead of against itself.
#[cfg(test)]
mod member_surface_tests {
    use super::*;
    use crate::analysis::type_body;
    use crate::syntax::{ParseConfig, parse_with_config};

    // --------------------------------------- frozen current-main walks

    /// `main`'s interface signature-flag walk: direct children, the first
    /// significant token of a `FunctionDeclaration` deciding call (`(`) or
    /// construct (`new`), any other node marking the body recovered.
    fn main_signature_flags(node: &GreenNode, start: TextPosition) -> (TypeSignatures, bool) {
        let mut signatures = TypeSignatures::default();
        let mut recovered = false;
        for (child, child_range) in children_with_ranges(node, start) {
            let GreenElement::Node(member) = child else {
                continue;
            };
            match member.kind() {
                SyntaxKind::FieldDeclaration => {}
                SyntaxKind::TypeIndexSignature => {}
                SyntaxKind::FunctionDeclaration => {
                    match tree::direct_significant_tokens_mapped(
                        &member,
                        child_range.start(),
                        Tok::from,
                    )
                    .first()
                    .map(|token| (token.kind, token.text))
                    {
                        Some((TokenKind::LParen, _)) => signatures.call = true,
                        Some((TokenKind::Ident, "new")) => signatures.construct = true,
                        _ => {}
                    }
                }
                _ => recovered = true,
            }
        }
        (signatures, recovered)
    }

    /// One member head as the two enumerations read it.
    #[derive(Debug, PartialEq, Eq)]
    struct LegacyHead {
        name: String,
        role: type_body::MemberRole,
        optional: bool,
        type_range: Option<TextRange>,
        payload: Option<TextRange>,
    }

    fn head_of(head: MemberHead) -> LegacyHead {
        LegacyHead {
            name: head.name_value().to_string(),
            role: match head.role() {
                ViewMemberRole::Property => type_body::MemberRole::Property,
                ViewMemberRole::Callable => type_body::MemberRole::Callable,
            },
            optional: head.optional(),
            type_range: head.type_range(),
            payload: head.type_annotation().map(|payload| payload.range()),
        }
    }

    /// `main`'s member enumeration, frozen: each direct child node cast by the
    /// member-head table. It deliberately does **not** call
    /// [`MemberBody::members`], which now projects the changed
    /// `member_declarations` sequence, so the sweep compares two independent
    /// enumerations.
    fn main_member_heads_raw(node: &GreenNode, start: TextPosition) -> Vec<MemberHead> {
        children_with_ranges(node, start)
            .into_iter()
            .filter_map(|(child, child_range)| match child {
                GreenElement::Node(child) => {
                    MemberHead::cast(NodeRef::new(&child, child_range.start()))
                }
                GreenElement::Token(_) => None,
            })
            .collect()
    }

    /// The same frozen heads as the sweep's POD shape.
    fn main_member_heads(node: &GreenNode, start: TextPosition) -> Vec<LegacyHead> {
        main_member_heads_raw(node, start)
            .into_iter()
            .map(head_of)
            .collect()
    }

    /// The same heads through the view `main` used for the flags.
    fn view_member_heads(node: &GreenNode, start: TextPosition) -> Vec<LegacyHead> {
        let Some(decl) = ContainerDecl::cast(NodeRef::new(node, start)) else {
            return Vec::new();
        };
        decl.members()
            .into_iter()
            .filter_map(|member| MemberHead::cast(member.node()))
            .map(head_of)
            .collect()
    }

    /// `main`'s `type_annotation`, `lower_type_expr` and `function_type`, frozen
    /// verbatim before the positioned-view migration.
    ///
    /// The three form one recursive reader: the frozen `lower_type_expr` calls
    /// these frozen annotation/function readers, and the type-literal branch calls
    /// the frozen member reader, so the oracle never re-enters production type
    /// lowering.
    /// Whether `kind` is one of the 21 type productions `main` lowered.
    ///
    /// This is the pre-slice table, kept only by the frozen oracle; production
    /// classification is [`TypeExpr::at`].
    fn main_is_type_kind(kind: SyntaxKind) -> bool {
        matches!(
            kind,
            SyntaxKind::TypeReference
                | SyntaxKind::QualifiedType
                | SyntaxKind::GenericType
                | SyntaxKind::ArrayType
                | SyntaxKind::IndexedAccessType
                | SyntaxKind::TupleType
                | SyntaxKind::UnionType
                | SyntaxKind::IntersectionType
                | SyntaxKind::FunctionType
                | SyntaxKind::ConstructorType
                | SyntaxKind::TypePredicate
                | SyntaxKind::ThisType
                | SyntaxKind::ParenthesizedType
                | SyntaxKind::LiteralType
                | SyntaxKind::TemplateLiteralType
                | SyntaxKind::TypeLiteral
                | SyntaxKind::ConditionalType
                | SyntaxKind::MappedType
                | SyntaxKind::ImportType
                | SyntaxKind::InferType
                | SyntaxKind::TypeOperator
        )
    }

    /// `main`'s direct type-child walk: the node's child nodes filtered by the
    /// frozen kind table, each with its absolute start and range.
    fn main_child_type_exprs(
        node: &GreenNode,
        start: TextPosition,
    ) -> Vec<(GreenNode, TextPosition, TextRange)> {
        children_with_ranges(node, start)
            .into_iter()
            .filter_map(|(child, range)| match child {
                GreenElement::Node(child_node) if main_is_type_kind(child_node.kind()) => {
                    Some((child_node, range.start(), range))
                }
                _ => None,
            })
            .collect()
    }

    fn main_type_annotation(
        module: &mut BodyLower,
        node: &GreenNode,
        start: TextPosition,
    ) -> Option<TypeRefId> {
        let children_types = main_child_type_exprs(node, start);
        let inner = children_types.first();
        inner.map(|(ty, _ty_start, ty_range)| main_lower_type_expr(module, ty, *ty_range))
    }

    fn main_lower_type_expr(
        module: &mut BodyLower,
        node: &GreenNode,
        range: TextRange,
    ) -> TypeRefId {
        let start = range.start();
        if !module.enter() {
            return module.type_ref(range, TypeRef::Unknown);
        }
        let lowered = match node.kind() {
            SyntaxKind::TypeReference => TypeRef::Name(first_identifier(node, start)),
            SyntaxKind::QualifiedType => TypeRef::Name(type_path(node, start)),
            SyntaxKind::GenericType => {
                let base = main_child_type_exprs(node, start)
                    .first()
                    .map_or_else(String::new, |(base, _base_start, _base_range)| {
                        type_path(base, start).to_string()
                    });
                let args = main_child_type_exprs(node, start)
                    .iter()
                    .skip(1)
                    .map(|(arg, _arg_start, arg_range)| {
                        main_lower_type_expr(module, arg, *arg_range)
                    })
                    .collect::<Vec<_>>();
                TypeRef::Generic {
                    base: base.into(),
                    args,
                }
            }
            SyntaxKind::ArrayType => {
                let element = main_child_type_exprs(node, start)
                    .first()
                    .map(|(element, _element_start, element_range)| {
                        main_lower_type_expr(module, element, *element_range)
                    })
                    .unwrap_or_else(|| module.type_ref(range, TypeRef::Unknown));
                TypeRef::Array(element)
            }
            SyntaxKind::IndexedAccessType => TypeRef::Unknown,
            SyntaxKind::TupleType => {
                let fields = main_child_type_exprs(node, start)
                    .iter()
                    .map(|(element, _element_start, element_range)| {
                        (main_lower_type_expr(module, element, *element_range), false)
                    })
                    .collect::<Vec<_>>();
                TypeRef::Tuple { fields }
            }
            SyntaxKind::UnionType => {
                let members = main_child_type_exprs(node, start)
                    .iter()
                    .map(|(member, _member_start, member_range)| {
                        main_lower_type_expr(module, member, *member_range)
                    })
                    .collect::<Vec<_>>();
                TypeRef::Union(members)
            }
            SyntaxKind::IntersectionType => {
                let members = main_child_type_exprs(node, start)
                    .iter()
                    .map(|(member, _member_start, member_range)| {
                        main_lower_type_expr(module, member, *member_range)
                    })
                    .collect::<Vec<_>>();
                TypeRef::Intersection(members)
            }
            SyntaxKind::FunctionType => main_function_type(module, node, start, range),
            SyntaxKind::ParenthesizedType => match main_child_type_exprs(node, start).first() {
                Some((inner, _inner_start, inner_range)) => {
                    return main_lower_type_expr(module, inner, *inner_range);
                }
                None => TypeRef::Unknown,
            },
            SyntaxKind::LiteralType => {
                // A negative numeric literal type keeps the `-` as its first
                // token (the parser models `let x: -1;` as a `LiteralType`
                // holding the sign and the literal), so the sign has to be
                // folded back in before the literal is interned.
                let tokens = tree::significant_tokens_mapped(node, start, Tok::from);
                let (negative, token) = match tokens.as_slice() {
                    [sign, literal, ..] if sign.kind == TokenKind::Minus => (true, *literal),
                    [literal, ..] => (false, *literal),
                    [] => return module.type_ref(range, TypeRef::Unknown),
                };
                match token.kind {
                    TokenKind::Number => {
                        parse_number(token.text).map_or(TypeRef::Unknown, |value| {
                            TypeRef::Literal(Lit::Number(if negative { -value } else { value }))
                        })
                    }
                    TokenKind::BigInt => {
                        bigint_digits(token.text).map_or(TypeRef::Unknown, |digits| {
                            TypeRef::Literal(Lit::BigInt(if negative {
                                format!("-{digits}").into()
                            } else {
                                digits
                            }))
                        })
                    }
                    // A type-position `-` only ever precedes a numeric literal
                    // (see `parse_type` in the syntax parser), so no other
                    // literal shape reaches here with a sign to fold in.
                    TokenKind::String if !negative => {
                        TypeRef::Literal(Lit::Str(unquote_string(token.text)))
                    }
                    TokenKind::Ident if !negative && token.text == "true" => {
                        TypeRef::Literal(Lit::Bool(true))
                    }
                    TokenKind::Ident if !negative && token.text == "false" => {
                        TypeRef::Literal(Lit::Bool(false))
                    }
                    _ => TypeRef::Unknown,
                }
            }
            SyntaxKind::TypeLiteral => main_type_literal(module, node, start),
            _ => TypeRef::Unknown,
        };
        let id = module.type_ref(range, lowered);
        module.leave();
        id
    }

    fn main_function_type(
        module: &mut BodyLower,
        node: &GreenNode,
        start: TextPosition,
        range: TextRange,
    ) -> TypeRef {
        let mut params: Vec<TypeParam> = Vec::new();
        // Declared parameter names, parallel to `params`; an empty entry stays
        // for a binding this walk cannot name. They are presentation: the
        // annotations below are what the type core keeps.
        let mut param_names: Vec<Box<str>> = Vec::new();
        let mut pending_name: Option<Box<str>> = None;
        // Whether the next significant token starts a parameter slot (right
        // after `(` or `,`). A destructuring pattern starts with `{`/`[`, so
        // only a plain binding name is recorded.
        let mut at_slot_start = false;
        let mut last_token = None;
        // A `...` belongs to the binding that follows it (`...xs: T[]`), so it
        // is held until the next annotation, exactly like `callable_parts`.
        let mut pending_rest = false;
        for (child, child_range) in children_with_ranges(node, start) {
            match child {
                GreenElement::Token(token) => {
                    if token.kind().is_trivia() {
                        continue;
                    }
                    match token_kind(token) {
                        TokenKind::LParen | TokenKind::Comma => {
                            at_slot_start = true;
                            pending_name = None;
                            last_token = None;
                            continue;
                        }
                        TokenKind::Ellipsis => {
                            pending_rest = true;
                            last_token = Some(TokenKind::Ellipsis);
                            continue;
                        }
                        TokenKind::Ident if at_slot_start => {
                            pending_name = Some(Box::from(token.text()));
                            at_slot_start = false;
                        }
                        _ => at_slot_start = false,
                    }
                    last_token = Some(token_kind(token));
                }
                GreenElement::Node(child_node) => {
                    at_slot_start = false;
                    if child_node.kind() == SyntaxKind::TypeAnnotation {
                        let optional = last_token == Some(TokenKind::Question);
                        let ty = main_type_annotation(module, &child_node, child_range.start())
                            .unwrap_or_else(|| module.type_ref(range, TypeRef::Unknown));
                        params.push(TypeParam {
                            ty,
                            optional,
                            rest: std::mem::take(&mut pending_rest),
                        });
                        param_names.push(pending_name.take().unwrap_or_default());
                        last_token = None;
                    }
                }
            }
        }
        let ret = main_child_type_exprs(node, start)
            .last()
            .map(|(ret, _ret_start, ret_range)| main_lower_type_expr(module, ret, *ret_range))
            .unwrap_or_else(|| module.type_ref(range, TypeRef::Unknown));
        TypeRef::Function {
            params,
            param_names,
            ret,
        }
    }

    /// `main`'s `index_signature`, verbatim: the module's own
    /// significant-token scan for the `readonly` modifier and the name, and the
    /// member's direct `TypeAnnotation` children for the key/value types.
    fn main_index_signature(
        module: &mut BodyLower,
        member: &GreenNode,
        start: TextPosition,
    ) -> Option<IndexSignatureRef> {
        let tokens = tree::direct_significant_tokens_mapped(member, start, Tok::from);
        let readonly = is_readonly_modifier(&tokens);
        let name = tokens
            .iter()
            .skip(usize::from(readonly))
            .find(|token| token.kind == TokenKind::Ident)
            .map(|token| Box::<str>::from(token.text))?;
        let mut annotations =
            children_with_ranges(member, start)
                .into_iter()
                .filter_map(|(child, child_range)| match child {
                    GreenElement::Node(node) if node.kind() == SyntaxKind::TypeAnnotation => {
                        main_type_annotation(module, &node, child_range.start())
                    }
                    _ => None,
                });
        Some(IndexSignatureRef {
            name,
            key: annotations.next()?,
            value: annotations.next()?,
            readonly,
        })
    }

    /// `main`'s `type_literal`, verbatim: the direct-child walk,
    /// the analysis POD member reader, and the frozen index-signature reader.
    fn main_type_literal(module: &mut BodyLower, node: &GreenNode, start: TextPosition) -> TypeRef {
        let mut props: Vec<(Option<Box<str>>, TypeRefId, bool)> = Vec::new();
        let mut call_signature = false;
        let mut construct_signature = false;
        let mut index_signatures: Vec<IndexSignatureRef> = Vec::new();
        let mut unmodeled_index_signature = false;
        let mut unmodeled_member = false;
        for (member, member_range) in children_with_ranges(node, start) {
            let GreenElement::Node(member_node) = member else {
                continue;
            };
            match member_node.kind() {
                SyntaxKind::TypePropertySignature => {
                    if is_readonly_modifier(&tree::direct_significant_tokens_mapped(
                        &member_node,
                        member_range.start(),
                        Tok::from,
                    )) {
                        unmodeled_member = true;
                    }
                    let head = type_body::read_member(&member_node, member_range.start());
                    let optional = head.as_ref().is_some_and(|member| member.optional);
                    let name = head.map(|member| member.name.into_boxed_str());
                    let ty = children_with_ranges(&member_node, member_range.start())
                        .iter()
                        .find_map(|(child, child_range)| match child {
                            GreenElement::Node(annotation)
                                if annotation.kind() == SyntaxKind::TypeAnnotation =>
                            {
                                main_type_annotation(module, annotation, child_range.start())
                            }
                            _ => None,
                        })
                        .unwrap_or_else(|| module.type_ref(member_range, TypeRef::Unknown));
                    props.push((name, ty, optional));
                }
                SyntaxKind::TypeMethodSignature | SyntaxKind::TypeAccessorSignature => {
                    unmodeled_member = true;
                    let name = type_body::read_member(&member_node, member_range.start())
                        .map(|member| member.name.into_boxed_str());
                    let (params, _) = main_annotation_signature(
                        module,
                        NodeRef::new(&member_node, member_range.start()),
                    );
                    let ret = main_child_type_exprs(&member_node, member_range.start())
                        .last()
                        .map(|(ret, _ret_start, ret_range)| {
                            main_lower_type_expr(module, ret, *ret_range)
                        })
                        .unwrap_or_else(|| module.type_ref(member_range, TypeRef::Unknown));
                    if let Some(name) = name {
                        // A method signature's object type is unrenderable
                        // (`unmodeled_member`), so its names have no consumer.
                        let ty = module.type_ref(
                            member_range,
                            TypeRef::Function {
                                params,
                                param_names: Vec::new(),
                                ret,
                            },
                        );
                        props.push((Some(name), ty, false));
                    }
                }
                SyntaxKind::TypeCallSignature => call_signature = true,
                SyntaxKind::TypeConstructSignature => construct_signature = true,
                SyntaxKind::TypeIndexSignature => {
                    match main_index_signature(module, &member_node, member_range.start()) {
                        Some(signature) => index_signatures.push(signature),
                        None => unmodeled_index_signature = true,
                    }
                }
                _ => {}
            }
        }
        TypeRef::Object {
            props,
            call_signature,
            construct_signature,
            index_signatures,
            unmodeled_index_signature,
            unmodeled_member,
        }
    }

    /// `main`'s body marker: any direct `{` token of the callable node, inside a
    /// parameter decorator's argument list included.
    fn main_callable_has_body(member: &NodeRef) -> bool {
        let Some(method) = MethodDecl::cast(member.clone()) else {
            return false;
        };
        let node = method.node();
        tree::direct_significant_tokens_mapped(node.syntax(), node.range().start(), Tok::from)
            .iter()
            .any(|token| token.kind == TokenKind::LBrace)
    }

    /// `main`'s declared-parameter walk: `ParamList`, every structural slot, the
    /// recovery sentinel at the slot's own range, names from `Parameter::name`.
    fn main_annotation_signature(
        module: &mut BodyLower,
        node: NodeRef,
    ) -> (Vec<TypeParam>, Vec<Box<str>>) {
        let Some(parameters) = MethodDecl::cast(node).and_then(|method| method.parameters()) else {
            return (Vec::new(), Vec::new());
        };
        let mut params: Vec<TypeParam> = Vec::new();
        let mut names: Vec<Box<str>> = Vec::new();
        for parameter in parameters.parameters() {
            let ty = match parameter.type_annotation() {
                Some(annotation) => {
                    main_type_annotation(module, annotation.syntax(), annotation.range().start())
                }
                .unwrap_or_else(|| module.type_ref(parameter.range(), TypeRef::Unknown)),
                None => module.type_ref(parameter.range(), TypeRef::Unknown),
            };
            params.push(TypeParam {
                ty,
                optional: parameter.is_optional(),
                rest: parameter.is_rest(),
            });
            names.push(
                parameter
                    .name()
                    .map_or_else(Box::default, |name| name.text().into()),
            );
        }
        (params, names)
    }

    /// `main`'s `lower_type_members_top`, verbatim: the direct-child
    /// flag walk, the `MemberBody` enumeration, the frozen parameter walk.
    fn main_lower_type_members_top(
        node: &GreenNode,
        range: TextRange,
        module: &mut BodyLower,
        map: &mut BodyMap,
    ) {
        let Some(name) = map
            .tree
            .items
            .iter()
            .find(|item| item.range == range)
            .and_then(|item| item.name.clone())
        else {
            return;
        };
        let is_class = map
            .tree
            .items
            .iter()
            .find(|item| item.range == range)
            .is_some_and(|item| {
                matches!(
                    item.kind,
                    crate::syntax::ast::ItemKind::Class | crate::syntax::ast::ItemKind::Struct
                )
            });
        if is_class {
            map.class_constructors
                .entry(name.clone().into())
                .or_default();
            map.class_heritage
                .insert(name.clone().into(), heritage_of(node, range.start()));
            let type_params = class_type_parameter_decls(node, range.start());
            map.class_type_params
                .insert(name.clone().into(), type_params);
        } else {
            let (signatures, recovered) = main_signature_flags(node, range.start());
            if !recovered {
                let entry = map.type_signatures.entry(name.clone().into()).or_default();
                entry.call |= signatures.call;
                entry.construct |= signatures.construct;
            }
        }
        if main_has_index_signature(node, range.start()) {
            map.type_index_signatures.insert(name.clone().into());
        }
        for head in main_member_heads_raw(node, range.start()) {
            let member = head.node();
            let member_range = member.range();
            if is_class && head.name_value() == "constructor" {
                let (params, names) = main_annotation_signature(module, member.clone());
                let ret = module.type_ref(member_range, TypeRef::Unknown);
                let signature = module.type_ref(
                    member_range,
                    TypeRef::Function {
                        params,
                        param_names: names.clone(),
                        ret,
                    },
                );
                let facts = map
                    .class_constructors
                    .entry(name.clone().into())
                    .or_default();
                let declared = DeclaredSignatureRef {
                    signature,
                    parameters: names,
                };
                if main_callable_has_body(&member) {
                    facts.implementations.push(declared);
                } else {
                    facts.signatures.push(declared);
                }
                continue;
            }
            if is_class
                && head.role() == ViewMemberRole::Callable
                && !main_callable_has_body(&member)
            {
                let (params, names) = main_annotation_signature(module, member.clone());
                let ret = MethodDecl::cast(member.clone())
                    .and_then(|method| method.signature_return_type())
                    .map(|ret| main_lower_type_expr(module, ret.syntax(), ret.range()))
                    .unwrap_or_else(|| module.type_ref(member_range, TypeRef::Unknown));
                let signature = module.type_ref(
                    member_range,
                    TypeRef::Function {
                        params,
                        param_names: names.clone(),
                        ret,
                    },
                );
                map.class_methods
                    .entry(name.clone().into())
                    .or_default()
                    .signatures
                    .entry(head.name_value().into())
                    .or_default()
                    .push(DeclaredSignatureRef {
                        signature,
                        parameters: names,
                    });
                continue;
            }
            if head.role() != ViewMemberRole::Property {
                continue;
            }
            let Some(type_range) = head.type_range() else {
                continue;
            };
            let Some(annotation) = head.type_annotation() else {
                continue;
            };
            let type_ref = main_lower_type_expr(module, annotation.syntax(), type_range);
            map.type_member_refs
                .entry(name.clone().into())
                .or_default()
                .insert(
                    head.name_value().into(),
                    TypeMemberRef {
                        type_ref,
                        optional: head.optional(),
                    },
                );
        }
    }

    fn main_has_index_signature(node: &GreenNode, start: TextPosition) -> bool {
        ContainerDecl::cast(NodeRef::new(node, start)).is_some_and(|decl| {
            decl.members()
                .iter()
                .any(|member| member.kind() == MemberKind::IndexSignature)
        })
    }

    /// The pre-view declared-parameter walk, frozen only to record
    /// the documented intentional differences §21 moved away from.
    fn pre_view_annotation_signature(
        module: &mut BodyLower,
        node: &GreenNode,
        start: TextPosition,
    ) -> (Vec<TypeParam>, Vec<Box<str>>) {
        let mut params: Vec<TypeParam> = Vec::new();
        let mut names: Vec<Box<str>> = Vec::new();
        let mut pending_rest = false;
        let mut depth = 0usize;
        let mut in_slot = false;
        for (child, child_range) in children_with_ranges(node, start) {
            match child {
                GreenElement::Token(token) => match token_kind(token) {
                    TokenKind::LParen => depth += 1,
                    TokenKind::RParen => {
                        depth = depth.saturating_sub(1);
                        in_slot = false;
                    }
                    TokenKind::Ellipsis if depth > 0 => pending_rest = true,
                    TokenKind::Question | TokenKind::Eq if depth > 0 => {
                        if let Some(last) = params.last_mut() {
                            last.optional = true;
                        }
                    }
                    TokenKind::Ident
                        if depth > 0 && !in_slot && !is_parameter_modifier_word(token.text()) =>
                    {
                        params.push(TypeParam {
                            ty: module.type_ref(child_range, TypeRef::Unknown),
                            optional: false,
                            rest: std::mem::take(&mut pending_rest),
                        });
                        names.push(token.text().into());
                        in_slot = true;
                    }
                    TokenKind::Comma if depth > 0 => in_slot = false,
                    _ => {}
                },
                GreenElement::Node(annotation)
                    if depth > 0 && annotation.kind() == SyntaxKind::TypeAnnotation =>
                {
                    if in_slot
                        && let Some(ty) = module.type_annotation(&annotation, child_range.start())
                        && let Some(last) = params.last_mut()
                    {
                        last.ty = ty;
                    }
                }
                GreenElement::Node(binding)
                    if depth > 0 && is_binding_slot_node(binding.kind()) =>
                {
                    if !in_slot {
                        params.push(TypeParam {
                            ty: module.type_ref(child_range, TypeRef::Unknown),
                            optional: false,
                            rest: std::mem::take(&mut pending_rest),
                        });
                        names.push(first_identifier(&binding, child_range.start()));
                        in_slot = true;
                    }
                }
                GreenElement::Node(_) => {}
            }
        }
        (params, names)
    }

    fn is_parameter_modifier_word(text: &str) -> bool {
        matches!(
            text,
            "public" | "private" | "protected" | "readonly" | "override"
        )
    }

    fn is_binding_slot_node(kind: SyntaxKind) -> bool {
        matches!(
            kind,
            SyntaxKind::BindingIdentifier
                | SyntaxKind::ObjectBindingPattern
                | SyntaxKind::ArrayBindingPattern
        )
    }

    // ------------------------------------------------------- harness

    /// The clean map a differential starts from: the parse's ItemTree with every
    /// member table emptied, so the manual lowering is the only writer.
    fn clean_map(parsed: &ParseOutput) -> BodyMap {
        let mut map = BodyMap::lower(parsed);
        map.class_constructors.clear();
        map.class_methods.clear();
        map.class_heritage.clear();
        map.class_type_params.clear();
        map.type_member_refs.clear();
        map.type_index_signatures.clear();
        map.type_signatures.clear();
        map
    }

    fn top_level_members(parsed: &ParseOutput) -> Vec<(GreenNode, TextRange)> {
        let mut offset = TextPosition::default();
        let mut out = Vec::new();
        for child in parsed.green.children() {
            let start = offset;
            let len = child.text_len();
            offset += len;
            let GreenElement::Node(node) = child else {
                continue;
            };
            if !matches!(
                node.kind(),
                SyntaxKind::ClassDeclaration | SyntaxKind::InterfaceDeclaration
            ) {
                continue;
            }
            out.push((node, TextRange::at(start, len)));
        }
        out
    }

    /// Lower every top-level class/interface of `source` with one of the two
    /// implementations, on its own module arena and its own fresh map.
    fn lower_members(source: &str, main: bool) -> (BodyLower, BodyMap) {
        let parsed = parse_with_config(source, ParseConfig::arkts());
        let mut map = clean_map(&parsed);
        let mut module = BodyLower::default();
        for (node, range) in top_level_members(&parsed) {
            if main {
                main_lower_type_members_top(&node, range, &mut module, &mut map);
            } else {
                lower_type_members_top(&node, range, &mut module, &mut map);
            }
        }
        (module, map)
    }

    /// Id-level equality with current `main`: the four member tables, the
    /// interface flags, the module type-ref arena (so a reordered or
    /// extra/missing interning fails) and its source map (so a retargeted range
    /// fails).
    fn assert_member_surface_agrees(source: &str) {
        let (main_module, main_map) = lower_members(source, true);
        let (view_module, view_map) = lower_members(source, false);
        assert_eq!(
            main_map.class_constructors, view_map.class_constructors,
            "{source}: constructor table"
        );
        assert_eq!(
            main_map.class_methods, view_map.class_methods,
            "{source}: method table"
        );
        assert_eq!(
            main_map.type_member_refs, view_map.type_member_refs,
            "{source}: property table"
        );
        assert_eq!(
            main_map.type_index_signatures, view_map.type_index_signatures,
            "{source}: index-signature table"
        );
        assert_eq!(
            main_map.class_heritage, view_map.class_heritage,
            "{source}: heritage"
        );
        assert_eq!(
            main_map.class_type_params, view_map.class_type_params,
            "{source}: type parameters"
        );
        assert_eq!(
            main_map.type_signatures, view_map.type_signatures,
            "{source}: interface signature flags"
        );
        assert_eq!(
            main_module.body, view_module.body,
            "{source}: module type-ref arena"
        );
        assert_eq!(
            main_module.type_ref_ranges, view_module.type_ref_ranges,
            "{source}: type-ref source map"
        );
        assert_eq!(main_map, view_map, "{source}: body map");
    }

    fn first_callable(source: &str) -> (GreenNode, TextPosition) {
        fn walk(
            node: &GreenNode,
            start: TextPosition,
            found: &mut Option<(GreenNode, TextPosition)>,
        ) {
            let mut offset = start;
            for child in node.children() {
                let len = child.text_len();
                if let GreenElement::Node(child_node) = &child {
                    if MethodDecl::cast(NodeRef::new(child_node, offset)).is_some() {
                        *found = Some((child_node.clone(), offset));
                        return;
                    }
                    walk(child_node, offset, found);
                    if found.is_some() {
                        return;
                    }
                }
                offset += len;
            }
        }
        let parsed = parse_with_config(source, ParseConfig::arkts());
        let mut found = None;
        walk(&parsed.green, TextPosition::default(), &mut found);
        found.expect("a callable member")
    }

    /// Which walk lowers the source's first callable's slots.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Walk {
        Main,
        View,
        PreView,
    }

    /// The declared slots the walk lowers for the source's first callable, plus
    /// the arena they were interned in. `TypeParam::ty` is the arena id, so two
    /// sides must agree on both the slot list and the ids it interned.
    fn slots(source: &str, walk: Walk) -> (Vec<String>, Vec<TypeParam>, BodyLower) {
        let (node, start) = first_callable(source);
        let mut module = BodyLower::default();
        let (params, names) = match walk {
            Walk::Main => main_annotation_signature(&mut module, NodeRef::new(&node, start)),
            Walk::View => module.annotation_signature(NodeRef::new(&node, start)),
            Walk::PreView => pre_view_annotation_signature(&mut module, &node, start),
        };
        (
            names.into_iter().map(String::from).collect(),
            params,
            module,
        )
    }

    /// The interface flags as the view derives them, for the flag differential
    /// beside the map-level one.
    fn view_member_signature_flags(
        node: &GreenNode,
        start: TextPosition,
    ) -> (TypeSignatures, bool) {
        let mut signatures = TypeSignatures::default();
        let mut recovered = false;
        let Some(decl) = ContainerDecl::cast(NodeRef::new(node, start)) else {
            return (signatures, true);
        };
        for member in decl.members() {
            match member.kind() {
                MemberKind::CallSignature => signatures.call = true,
                MemberKind::ConstructSignature => signatures.construct = true,
                MemberKind::Other => recovered = true,
                MemberKind::Field
                | MemberKind::IndexSignature
                | MemberKind::Method
                | MemberKind::Constructor
                | MemberKind::GetAccessor
                | MemberKind::SetAccessor => {}
            }
        }
        (signatures, recovered)
    }

    // ------------------------------------------------------- equivalence

    /// Shapes on which the view must answer exactly current `main`: arity,
    /// names, optional/rest markers, annotation payloads, the interface flags,
    /// the member heads and the interned type-ref sequence with its ranges.
    #[test]
    fn the_member_surface_and_slots_match_current_main() {
        for source in [
            "class A {}",
            "class A { constructor() {} }",
            "class A { constructor(x: number) {} }",
            "class A { constructor(x) {} }",
            "class A { constructor(x: number, y: string) {} }",
            "class A { constructor(x?: number) {} }",
            "class A { constructor(x: number = 1) {} }",
            "class A { constructor(...xs: number[]) {} }",
            "class A { constructor(x: number, ...rest: string[]) {} }",
            "class A { constructor(private x: number, readonly y?: string) {} }",
            "class A { constructor(public x: number) {} }",
            "class A { constructor(public: number) {} }",
            "class A { constructor({ x, y }: Point) {} }",
            "class A { constructor([a, b]: number[]) {} }",
            "class A { constructor(callback: (a: number, b: number) => void) {} }",
            "class A { constructor(cb = (a, b) => a) {} }",
            "class A { constructor(x = f(1, 2), y: number) {} }",
            "class A { constructor(x: { a: number, b: string }) {} }",
            "class A { constructor(this: A, a: number) {} }",
            "class A { constructor(值: number) {} }",
            "class A { constructor(\r\n  x: number,\r\n  y?: string\r\n) {} }",
            "class A { constructor(x: number, y = 1) {} }",
            "class A { constructor(, x: number) {} }",
            "class A { constructor(x: number,) {} }",
            "class A { constructor(= 1) {} }",
            "class A { constructor(: number) {} }",
            "class A { constructor(123) {} }",
            "class A { constructor(x }",
            "class A<T> { constructor(v: T) {} }",
            "class A extends Base {}",
            "class A<T extends Base> extends Base<T> implements I { value: T; m<U>(u: U): U { return u } }",
            "class A { constructor(x: number); constructor(x: number) {} }",
            "class A { m(a: number): void; m(a: number) { } }",
            "class A { get s(): number { return 1 } set s(v: number) {} }",
            "class A { /*c*/ constructor(/*x*/ a: number /*y*/) {} }",
            "class A { constructor(@Decorate(1, 2) x: number) {} }",
            "class A { constructor(@Dec x: number) {} }",
            "class A { constructor(a: number b: string) {} }",
            "class A { constructor(in: number) {} }",
            "class A { constructor(for: number) {} }",
            "class A { m(in: number): void; m(in: number) {} }",
            "class A { constructor(in: number); constructor(in: string); constructor(in: any) {} }",
            "interface I {}",
            "interface I extends Base {}",
            "interface I<T> extends Base<T> { value: T; m<U>(u: U): U; }",
            "interface I { (x: number): void; new (): I; m(): void; new: number; }",
            "interface I { get s(): number; set s(v: number); [k: string]: number; }",
            "interface I { <T>(x: T): T; }",
            "interface I { x: number }",
            "interface I",
            "interface I { m(a: number }",
            "class A { constructor(x",
            "class A { m(): void",
            "interface I { (x: number)",
            "interface I { m(): void",
            "interface I extends Base { (): void",
            "class A { p: { m(a: number, b?: string): void } }",
            "class A { p: { (x: number): void; new (): A } }",
            "class A { p: { run: (a: number) => void } }",
            "interface I { p: { m(a: number): void } }",
            "class A { m(): { run(a: number): void }; }",
            "class A { constructor(cb: (x: { m(a: number): void }) => void) {} }",
            // Type-literal member enumeration: call/construct/index
            // signatures, `readonly`, nested literals, and the recovered/junk
            // shapes the typed member table must preserve.
            "class A { p: { a: number; b?: string } }",
            "class A { p: { readonly a: number } }",
            "class A { p: { readonly: number } }",
            "class A { p: { readonly?: string } }",
            "class A { p: { readonly \"a\": number; readonly 1: number } }",
            "class A { p: { m(a: number): void; get g(): number; set g(v: number) } }",
            "class A { p: { (): void } }",
            "class A { p: { new (): A } }",
            "class A { p: { (x: number): void; new (): A; m(a: number): void } }",
            "class A { p: { [k: string]: number } }",
            "class A { p: { readonly [k: string]: number } }",
            "class A { p: { [readonly: string]: number } }",
            "class A { p: { readonly [readonly: string]: number } }",
            "class A { p: { [k: number]: string; [k: string]: A } }",
            "class A { p: { a: { b: { c: readonly [k: string]: A } } } }",
            "class A { p: { readonly [k: string]: { nested: readonly [n: string]: number } } }",
            "class A { p: { a: number; readonly b: string; [k: string]: boolean; (): void } }",
            "class A { p: { : number } }",
            "class A { p: { readonly } }",
            "class A { p: { a: } }",
            "class A { p: { [k: string] } }",
            "class A { p: { m( } }",
            "class A { p: { ",
            "class A { p: { 名字: 数字; } }",
            "class A { p: {\r\n  readonly 名字?: string\r\n} }",
            // The body marker's decorator-argument correction (intentional).
            "class A { m(@Dec(x) value: number): void; m(value: number) {} }",
        ] {
            assert_member_surface_agrees(source);
            for (node, range) in top_level_members(&parse_with_config(source, ParseConfig::arkts()))
            {
                if node.kind() == SyntaxKind::InterfaceDeclaration {
                    let main_flags = main_signature_flags(&node, range.start());
                    assert_eq!(
                        main_flags,
                        view_member_signature_flags(&node, range.start()),
                        "{source}: member-surface flags"
                    );
                }
                assert_eq!(
                    main_member_heads(&node, range.start()),
                    view_member_heads(&node, range.start()),
                    "{source}: member heads"
                );
            }
        }
    }

    /// Every `TypeLiteral` node of the tree, with its absolute start. A literal
    /// is compared independently, so a nested one cannot hide behind its
    /// parent's lowering.
    fn type_literals(
        node: &GreenNode,
        start: TextPosition,
        out: &mut Vec<(GreenNode, TextPosition)>,
    ) {
        let mut offset = start;
        for child in node.children() {
            let len = child.text_len();
            if let GreenElement::Node(child_node) = &child {
                if child_node.kind() == SyntaxKind::TypeLiteral {
                    out.push((child_node.clone(), offset));
                }
                type_literals(child_node, offset, out);
            }
            offset += len;
        }
    }

    /// One type literal lowered twice on fresh arenas: current `main`'s
    /// direct-child/POD walk and the typed member surface. The lowered
    /// [`TypeRef`] (its property table included), the interned type-ref arena
    /// and the source-map ranges must be identical id for id.
    fn assert_type_literal_agrees(node: &GreenNode, start: TextPosition, source: &str) {
        let mut main = BodyLower::default();
        let main_ty = main_type_literal(&mut main, node, start);
        let mut view = BodyLower::default();
        let view_ty = view.type_literal(node, start);
        assert_eq!(main_ty, view_ty, "{source}: type literal");
        assert_eq!(main.body, view.body, "{source}: type-ref arena");
        assert_eq!(
            main.type_ref_ranges, view.type_ref_ranges,
            "{source}: type-ref source map"
        );
    }

    fn lower_first_type_literal(source: &str) -> (TypeRef, BodyLower) {
        let parsed = parse_with_config(source, ParseConfig::arkts());
        let mut literals = Vec::new();
        type_literals(&parsed.green, TextPosition::default(), &mut literals);
        let (node, start) = literals.into_iter().next().expect("a type literal");
        let mut module = BodyLower::default();
        let ty = module.type_literal(&node, start);
        (ty, module)
    }

    /// The type-literal surface against current `main`: call/construct/index
    /// signatures, `readonly` on properties and index signatures, methods,
    /// accessors, nested literals, and recovered/junk members. Every literal of
    /// every shape is compared, and the literal count is pinned so a parser or
    /// shape-list change cannot silently empty the sweep.
    #[test]
    fn the_type_literal_surface_matches_current_main() {
        let shapes = [
            "type T = { a: number }",
            "type T = { a: number; b?: string }",
            "type T = { readonly a: number }",
            "type T = { readonly: number }",
            "type T = { readonly?: string }",
            "type T = { readonly \"a\": number; readonly 1: number }",
            "type T = { readonly [k]: number }",
            "type T = { m(a: number): void }",
            "type T = { m(a: number): number }",
            "type T = { m<T>(a: T): T }",
            "type T = { get g(): number }",
            "type T = { set g(v: number) }",
            "type T = { (): void }",
            "type T = { (x: number): void }",
            "type T = { new (): T }",
            "type T = { new (x: number): T }",
            "type T = { (x: number): void; new (): T; m(a: number): void }",
            "type T = { [k: string]: number }",
            "type T = { readonly [k: string]: number }",
            "type T = { [readonly: string]: number }",
            "type T = { readonly [readonly: string]: number }",
            "type T = { [k: number]: string; [k: string]: T }",
            "type T = { a: { b: string } }",
            "type T = { a: { readonly b: number; m(): void } }",
            "type T = { readonly [k: string]: { nested: readonly [n: string]: number } }",
            "type T = { : number }",
            "type T = { readonly }",
            "type T = { a: }",
            "type T = { [k: string] }",
            "type T = { m( }",
            "type T = { ",
            "type T = { 名字: 数字; }",
            "type T = {\r\n  readonly 名字?: string\r\n}",
            "const x: { a: number } = value;",
            "function f(x: { readonly a: number }): { (): void } { return null!; }",
            "class A { p: { a: number }; q: { [k: string]: A } }",
            "class A { m(): { a: number } { return { a: 1 }; } }",
            "interface I { p: { m(a: number): void } }",
        ];
        let mut literals_seen = 0usize;
        for source in shapes {
            let parsed = parse_with_config(source, ParseConfig::arkts());
            let mut literals = Vec::new();
            type_literals(&parsed.green, TextPosition::default(), &mut literals);
            assert!(!literals.is_empty(), "{source}: no type literal to compare");
            literals_seen += literals.len();
            for (node, start) in literals {
                assert_type_literal_agrees(&node, start, source);
            }
        }
        assert_eq!(
            literals_seen, 43,
            "the shape matrix's type-literal count (measured)"
        );
    }

    /// The property path's annotation fallback: when the head reader refuses a
    /// member (a computed name), the annotation payload is still lowered; when
    /// the annotation carries a recovered non-type node, no type is invented and
    /// the sentinel is interned at the member's own range. Both edges are what
    /// the old direct-child reader answered, and the differential only proves
    /// them indirectly.
    #[test]
    fn the_property_annotation_fallback_pins_headless_and_recovered_edges() {
        let source = "type T = { [Symbol.iterator]: number }";
        let (ty, module) = lower_first_type_literal(source);
        let TypeRef::Object { props, .. } = ty else {
            panic!("a type literal lowers to an object");
        };
        assert_eq!(props.len(), 1, "{source}: one property");
        assert_eq!(props[0].0, None, "{source}: no declared head name");
        let range = module.type_ref_ranges[props[0].1.index()];
        assert_eq!(
            &source[usize::from(range.start())..usize::from(range.end())],
            "number",
            "{source}: the fallback lowers the annotation payload"
        );
        assert_eq!(
            module.body.type_refs[props[0].1.index()],
            TypeRef::Name("number".into()),
            "{source}"
        );

        let source = "type T = { a: }";
        let (ty, module) = lower_first_type_literal(source);
        let TypeRef::Object { props, .. } = ty else {
            panic!("a type literal lowers to an object");
        };
        assert_eq!(props.len(), 1, "{source}: the recovered property is kept");
        assert_eq!(props[0].0.as_deref(), Some("a"), "{source}");
        assert_eq!(
            module.body.type_refs[props[0].1.index()],
            TypeRef::Unknown,
            "{source}: a recovered annotation payload invents no type"
        );
        let range = module.type_ref_ranges[props[0].1.index()];
        assert_eq!(
            usize::from(range.start()),
            source.find('a').expect("the member name"),
            "{source}: the sentinel is at the member's own range"
        );
    }

    /// The body-marker correction is the one intentional difference in this
    /// slice: current `main` reads a `{` anywhere in the callable's token run,
    /// the view reads only the slots after the parameter list. Every row states
    /// both answers, so neither side can drift silently.
    #[test]
    fn the_body_marker_correction_is_the_documented_intentional_difference() {
        for (source, main, view) in [
            ("class A { m() {} }", true, true),
            ("class A { m(); }", false, false),
            ("class A { constructor() {} }", true, true),
            (
                "class A { constructor(@Dec({ x: 1 }) value: number) {} }",
                true,
                true,
            ),
            ("class A { @Dec({ x: 1 }) m(): void; }", true, false),
            ("class A { @Dec({ x: 1 }) m(): void {} }", true, true),
            (
                "class A { @Dec({ x: 1 }) constructor(): void; }",
                true,
                false,
            ),
            (
                "class A { m(@Dec({ x: 1 }) value: number): void; }",
                true,
                false,
            ),
            (
                "class A { m(@Dec({ x: 1 }) value: number): void {} }",
                true,
                true,
            ),
            ("class A { m(@Dec(x) value: number): void; }", false, false),
            ("class A { m(): { x: number }; }", false, false),
            (
                "class A { m(): { x: number } { return { x: 1 }; } }",
                true,
                true,
            ),
            ("class A { m(value = { x: 1 }): void; }", false, false),
            ("class A { m(value = { x: 1 }): void {} }", true, true),
            // An unclosed parameter list leaves no body slot on either side;
            // the marker is fail-closed, not "any brace the recovery kept".
            ("class A { m(a: number { } }", false, false),
            ("class A { m(a: number", false, false),
        ] {
            let (node, start) = first_callable(source);
            let member = NodeRef::new(&node, start);
            assert_eq!(
                main_callable_has_body(&member),
                main,
                "{source}: current-main body marker"
            );
            assert_eq!(
                callable_has_body(&member),
                view,
                "{source}: typed-view body marker"
            );
        }
    }

    /// The frozen walk uses `main_callable_has_body`, so the decorated shapes
    /// the marker correction changes are intentionally outside the equivalence
    /// matrix. This test asserts the difference where it is observable — in the
    /// lowered member tables — and pins its direction instead of leaving the
    /// exclusion implicit.
    #[test]
    fn the_decorator_body_marker_difference_changes_the_member_tables() {
        // A bodyless decorated overload beside its implementation: current
        // `main` reads both as implementations and records no bodyless method
        // signature; the view records the first as a signature.
        let source = "class A { m(@Dec({ x: 1 }) value: number): void; m(value: number) {} }";
        let (_, main) = lower_members(source, true);
        let (_, view) = lower_members(source, false);
        assert!(
            !main.class_methods.contains_key("A"),
            "{source}: main sees no signature"
        );
        let view_methods = view
            .class_methods
            .get("A")
            .expect("the view records the bodyless overload signature");
        assert_eq!(
            view_methods
                .signatures
                .keys()
                .map(|name| name.as_ref())
                .collect::<Vec<_>>(),
            ["m"],
            "{source}: the view's signature group"
        );

        // A lone bodyless decorated signature: the same split, with no
        // implementation to merge.
        let source = "class A { m(@Dec({ x: 1 }) value: number): void; }";
        let (_, main) = lower_members(source, true);
        let (_, view) = lower_members(source, false);
        assert!(!main.class_methods.contains_key("A"), "{source}");
        assert!(view.class_methods.contains_key("A"), "{source}");

        // Constructor overloads: main counts both as implementations, the view
        // keeps one signature + one implementation.
        let source =
            "class A { constructor(@Dec({ x: 1 }) value: number); constructor(value: number) {} }";
        let (_, main) = lower_members(source, true);
        let (_, view) = lower_members(source, false);
        let main_constructors = main.class_constructors.get("A").expect("visited class");
        assert!(main_constructors.signatures.is_empty(), "{source}: main");
        assert_eq!(main_constructors.implementations.len(), 2, "{source}: main");
        let view_constructors = view.class_constructors.get("A").expect("visited class");
        assert_eq!(
            view_constructors.signatures.len(),
            1,
            "{source}: the view keeps the signature"
        );
        assert_eq!(
            view_constructors.implementations.len(),
            1,
            "{source}: the view keeps the implementation"
        );
    }

    /// Value-side signature slots (class constructors and methods) against
    /// current `main`: names, arity, optional/rest and the interned ids.
    #[test]
    fn value_side_signature_slots_match_current_main() {
        for source in [
            "class A { constructor() {} }",
            "class A { constructor(x: number) {} }",
            "class A { constructor(x) {} }",
            "class A { constructor(x?: number) {} }",
            "class A { constructor(x: number = 1) {} }",
            "class A { constructor(...xs: number[]) {} }",
            "class A { constructor(private x: number, readonly y?: string) {} }",
            "class A { constructor(public x: number) {} }",
            "class A { constructor(public: number) {} }",
            "class A { constructor({ x, y }: Point) {} }",
            "class A { constructor([a, b]: number[]) {} }",
            "class A { constructor(this: A, a: number) {} }",
            "class A { constructor(123) {} }",
            "class A { constructor(= 1) {} }",
            "class A { constructor(: number) {} }",
            "class A { constructor(x: number, y = 1) {} }",
            "class A { constructor(@Decorate(1, 2) x: number) {} }",
            "class A { constructor(@Dec x: number) {} }",
            "class A { constructor(a: number b: string) {} }",
            "class A { constructor(in: number) {} }",
            "class A { constructor(for: number) {} }",
            "class A { m(in: number): void; }",
            "class A { constructor(in: number); constructor(in: string); constructor(in: any) {} }",
            "class A { m(a: number): void; }",
            "class A { constructor(x: number); constructor(x: number) {} }",
        ] {
            let (main_names, main_params, main_module) = slots(source, Walk::Main);
            let (view_names, view_params, view_module) = slots(source, Walk::View);
            assert_eq!(main_names, view_names, "{source}: names");
            assert_eq!(main_params, view_params, "{source}: slots and ids");
            assert_eq!(main_module.body, view_module.body, "{source}: arena");
        }
    }

    /// A type-side signature has no binding node, so current `main` reports an
    /// empty name for its slots. The view answers the bare token; that is the
    /// one view-level correction in this slice, and it changes no lowered value
    /// (types and ids stay identical — `annotation_params` drops the names).
    #[test]
    fn type_side_signature_slots_keep_their_declared_names() {
        for (source, main_names, view_names) in [
            (
                "class A { p: { m(a: number, b?: string): void } }",
                vec!["", ""],
                vec!["a", "b"],
            ),
            ("class A { p: { m(a): void } }", vec![""], vec!["a"]),
            ("class A { p: { m<T>(a: T): T } }", vec![""], vec!["a"]),
            (
                "interface I { (x: number, y?: string): void }",
                vec!["", ""],
                vec!["x", "y"],
            ),
        ] {
            let (main_names_actual, main_params, main_module) = slots(source, Walk::Main);
            let (view_names_actual, view_params, view_module) = slots(source, Walk::View);
            assert_eq!(main_names_actual, main_names, "{source}: main names");
            assert_eq!(view_names_actual, view_names, "{source}: view names");
            assert_eq!(main_params, view_params, "{source}: types and ids");
            assert_eq!(main_module.body, view_module.body, "{source}: arena");
        }
    }

    /// The intentional differences §21 recorded, kept as current `main`'s
    /// behaviour: the pre-view walk named decorator runs as parameters and never
    /// admitted a junk slot, while the slot view keeps
    /// the decorator in its slot and counts every structural slot.
    #[test]
    fn the_documented_pre_view_differences_are_pinned() {
        // Decorators: the pre-view walk counts the decorator's own name as a
        // parameter (its argument list's comma restarts the slot); the view
        // keeps the decorator run in the slot it precedes.
        let (pre_names, _, _) = slots(
            "class A { constructor(@Decorate(1, 2) x: number) {} }",
            Walk::PreView,
        );
        assert_eq!(pre_names, ["Decorate", "x"]);
        let (main_names, _, _) = slots(
            "class A { constructor(@Decorate(1, 2) x: number) {} }",
            Walk::Main,
        );
        assert_eq!(main_names, ["x"]);
        let (pre_names, _, _) = slots("class A { constructor(@Dec x: number) {} }", Walk::PreView);
        assert_eq!(
            pre_names,
            ["Dec"],
            "the walk swallowed `x` behind the decorator"
        );
        let (main_names, _, _) = slots("class A { constructor(@Dec x: number) {} }", Walk::Main);
        assert_eq!(main_names, ["x"]);

        // Junk slots: the pre-view walk never started them; current `main`
        // counts the structural slot the source wrote, unnamed.
        for source in [
            "class A { constructor(123) {} }",
            "class A { constructor(= 1) {} }",
        ] {
            let (pre_names, pre_params, _) = slots(source, Walk::PreView);
            assert!(pre_names.is_empty(), "{source}: the walk started no slot");
            assert!(pre_params.is_empty(), "{source}");
            let (main_names, main_params, _) = slots(source, Walk::Main);
            assert_eq!(main_names, [""], "{source}: one unnamed slot on main");
            assert_eq!(main_params.len(), 1, "{source}");
            let (view_names, view_params, _) = slots(source, Walk::View);
            assert_eq!(view_names, main_names, "{source}");
            assert_eq!(view_params, main_params, "{source}");
        }

        // A missing comma: current `main` keeps the slot's first annotation; the
        // pre-view walk attached the last one it saw.
        let source = "class A { constructor(a: number b: string) {} }";
        let (main_names, main_params, main_module) = slots(source, Walk::Main);
        let (view_names, view_params, view_module) = slots(source, Walk::View);
        assert_eq!(main_names, view_names);
        assert_eq!(main_params, view_params);
        assert_eq!(main_module.body, view_module.body);
        assert_eq!(
            main_module.body.type_refs[main_params[0].ty.index()],
            TypeRef::Name("number".into()),
            "main keeps the slot's first annotation"
        );
        let (_, pre_params, pre_module) = slots(source, Walk::PreView);
        assert_eq!(
            pre_module.body.type_refs[pre_params[0].ty.index()],
            TypeRef::Name("string".into()),
            "the pre-view walk kept the last annotation"
        );

        // `constructor(public: number)`: the parser recovers `public` as the
        // parameter binding, so even the pre-view walk names it; no difference.
        let (pre_names, _, _) = slots("class A { constructor(public: number) {} }", Walk::PreView);
        let (main_names, _, _) = slots("class A { constructor(public: number) {} }", Walk::Main);
        assert_eq!(pre_names, main_names);
        assert_eq!(main_names, ["public"]);
    }

    /// Every top-level class/interface of the committed positive corpus is
    /// lowered twice (current main and the view) and must agree id for id. The
    /// coverage counters are pinned so a corpus or parser change cannot silently
    /// empty the sweep.
    #[test]
    fn the_positive_corpus_agrees_id_for_id() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/reference/syntax");
        let cases = arkts_lsp_test_support::legacy_corpus::load(
            &root,
            arkts_lsp_test_support::legacy_corpus::POSITIVE_MANIFEST,
        )
        .expect("migrated positive corpus");
        let mut sources = 0;
        let mut classes = 0;
        let mut interfaces = 0;
        let mut constructor_facts = 0;
        let mut method_facts = 0;
        let mut type_literal_signatures = 0;
        let mut type_literals_seen = 0;
        for case in &cases {
            sources += 1;
            assert_member_surface_agrees(&case.source);
            let (_, map) = lower_members(&case.source, false);
            for facts in map.class_constructors.values() {
                constructor_facts += facts.signatures.len() + facts.implementations.len();
            }
            for methods in map.class_methods.values() {
                for signatures in methods.signatures.values() {
                    method_facts += signatures.len();
                }
            }
            let parsed = parse_with_config(&case.source, ParseConfig::arkts());
            let mut literals = Vec::new();
            type_literals(&parsed.green, TextPosition::default(), &mut literals);
            type_literals_seen += literals.len();
            for (node, start) in literals {
                assert_type_literal_agrees(&node, start, &case.source);
            }
            for (node, _) in top_level_members(&parsed) {
                if node.kind() == SyntaxKind::ClassDeclaration {
                    classes += 1;
                } else {
                    interfaces += 1;
                }
            }
            type_literal_signatures += count_type_literal_signatures(&parsed.green);
        }
        assert_eq!(sources, 149);
        assert_eq!(classes, 11);
        assert_eq!(interfaces, 5);
        assert_eq!(constructor_facts, 2);
        assert_eq!(method_facts, 1);
        assert_eq!(type_literal_signatures, 0);
        assert_eq!(type_literals_seen, 0);

        // The positive corpus has no type literal, so the recovery corpus is
        // the second frozen input: every literal it does parse is compared on
        // exactly the same terms, and the count is pinned.
        let recovery = arkts_lsp_test_support::legacy_corpus::load(
            &root,
            arkts_lsp_test_support::legacy_corpus::RECOVERY_MANIFEST,
        )
        .expect("migrated recovery corpus");
        let mut recovery_literals = 0;
        for case in &recovery {
            let parsed = parse_with_config(&case.source, ParseConfig::arkts());
            let mut literals = Vec::new();
            type_literals(&parsed.green, TextPosition::default(), &mut literals);
            recovery_literals += literals.len();
            for (node, start) in literals {
                assert_type_literal_agrees(&node, start, &case.source);
            }
        }
        assert_eq!(
            recovery_literals, 1,
            "the recovery corpus's type-literal count (measured)"
        );
    }

    fn count_type_literal_signatures(node: &GreenNode) -> usize {
        let mut count = 0;
        for child in node.children() {
            if let GreenElement::Node(node) = child {
                if matches!(
                    node.kind(),
                    SyntaxKind::TypeMethodSignature | SyntaxKind::TypeAccessorSignature
                ) {
                    count += 1;
                }
                count += count_type_literal_signatures(&node);
            }
        }
        count
    }

    // -------------------------------------- positioned type lowering

    /// The type-expression shapes the positioned views must lower exactly like
    /// current main. Each source is a complete file; the sweep lowers every
    /// type production it contains (annotations, aliases, members and nested
    /// productions) on two fresh arenas.
    const TYPE_LOWERING_SHAPES: &[&str] = &[
        "type T = A;",
        "type T = \"literal\";",
        "type T = 1 | 2 | 3;",
        "type T = A | B | C;",
        "type T = A & B & C;",
        "type T = A & B | C & D;",
        "type T = (A | B) & C;",
        "type T = A[];",
        "type T = (A | B)[];",
        "type T = A[][];",
        "type T = [A, B];",
        "type T = [a: A, b?: B];",
        "type T = [A, ...B[]];",
        "type T = [];",
        "type T = (a: A, b: B) => C;",
        "type T = (a: A, b?: B) => C;",
        "type T = (...xs: A[]) => B;",
        "type T = () => void;",
        "type T = new (a: A) => B;",
        "type T = abstract new (a: A) => B;",
        "type T = { a: A; b?: B };",
        "type T = { m(c: C): D };",
        "type T = { [k: string]: E };",
        "type T = { (): void };",
        "type T = { new (): Date };",
        "type T = { a: { b: T } };",
        "type T = { readonly a: A };",
        "type T = keyof T;",
        "type T = typeof value;",
        "type T = keyof typeof value;",
        "type T = readonly A[];",
        "type T = unique symbol;",
        "type T = (x: unknown) => x is Foo;",
        "type T = (x: unknown) => asserts x is Foo;",
        "type T = (this: unknown) => this is Foo;",
        "type T = (A);",
        "type T = ((A | B));",
        "type T = Result<A, B>;",
        "type T = Result<Array<A>, Map<K, V>>;",
        "type T = A.B<C>;",
        "type T = A.B.C;",
        "type T = A.B.C<D>;",
        "type T = `a${T}b`;",
        "type T = T[K];",
        "type T = T extends U ? X : Y;",
        "type T = { [K in keyof T]: T[K] };",
        "type T = T extends Array<infer U> ? U : never;",
        "type T = import(\"m\").T;",
        "type T = this;",
        "type T = (a: A) => (b: B) => C;",
        "type T = Handler<(a: A) => B>;",
        "type T = Array<A | B>;",
        "type T = A<B<C<D>>>;",
        "type T = -1;",
        "type T = true | false | null | undefined;",
        "type T = string | number | boolean;",
        "type T = Array<;",
        "type T = A |;",
        "type T = { a: };",
        "type T = (A;",
        "type T = [A,;",
        "type T = typeof;",
        "type T = keyof;",
        "type T = new (;",
        "type T = Result<A,;",
        "type T = (a: A) => ;",
        "type T = A /// trailing comment\n| B;",
        "type T = A |\r\n  B;",
        "type T = 值 | 类型;",
    ];

    /// The number of matrix sources, pinned so the sweep cannot shrink.
    const TYPE_LOWERING_SHAPE_COUNT: usize = 69;

    /// Every type production below `node`, with its absolute start.
    fn type_expr_nodes(
        node: &GreenNode,
        start: TextPosition,
        out: &mut Vec<(GreenNode, TextPosition)>,
    ) {
        let mut offset = start;
        for child in node.children() {
            let child_start = offset;
            offset += child.text_len();
            if let GreenElement::Node(child_node) = child {
                if TypeExpr::cast(&child_node).is_some() {
                    out.push((child_node.clone(), child_start));
                }
                type_expr_nodes(&child_node, child_start, out);
            }
        }
    }

    /// Lower every type production in `source` on the frozen `main` reader and
    /// on the positioned views, and compare the returned id, the type-ref arena
    /// and the source map. Returns the number of productions compared.
    fn assert_type_lowering_agrees(source: &str) -> usize {
        let parsed = parse_with_config(source, ParseConfig::arkts());
        let mut nodes = Vec::new();
        type_expr_nodes(&parsed.green, TextPosition::default(), &mut nodes);
        for (node, start) in &nodes {
            let range = TextRange::at(*start, node.text_len());
            let mut main = BodyLower::default();
            let main_id = main_lower_type_expr(&mut main, node, range);
            let mut view = BodyLower::default();
            let ty = TypeExpr::at(NodeRef::new(node, *start)).unwrap_or_else(|| {
                panic!("a type production casts to the positioned view: {source}")
            });
            let view_id = view.lower_type_expr(&ty);
            assert_eq!(
                main_id, view_id,
                "the lowered root id differs for {node:?} in {source}"
            );
            assert_eq!(
                main.body.type_refs, view.body.type_refs,
                "the type-ref arena differs for {node:?} in {source}"
            );
            assert_eq!(
                main.type_ref_ranges, view.type_ref_ranges,
                "the type-ref source map differs for {node:?} in {source}"
            );
        }
        nodes.len()
    }

    #[test]
    fn the_positioned_type_lowering_matches_current_main() {
        assert_eq!(TYPE_LOWERING_SHAPES.len(), TYPE_LOWERING_SHAPE_COUNT);
        let mut compared = 0;
        for source in TYPE_LOWERING_SHAPES {
            compared += assert_type_lowering_agrees(source);
        }
        assert_eq!(
            compared, 231,
            "the matrix's type-production count (measured)"
        );
    }

    #[test]
    fn the_positioned_type_lowering_matches_current_main_on_the_positive_corpus() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/reference/syntax");
        let cases = arkts_lsp_test_support::legacy_corpus::load(
            &root,
            arkts_lsp_test_support::legacy_corpus::POSITIVE_MANIFEST,
        )
        .expect("migrated positive corpus");
        let mut sources = 0;
        let mut compared = 0;
        for case in &cases {
            sources += 1;
            compared += assert_type_lowering_agrees(&case.source);
        }
        assert_eq!(sources, 149);
        assert_eq!(
            compared, 338,
            "the positive corpus's type-production count (measured)"
        );
    }
}

#[cfg(test)]
mod pattern_tests {
    use super::*;
    use crate::syntax::{ParseConfig, parse_with_config};

    // ------------------------------------------- frozen current-main walks

    fn main_is_binding_kind(kind: SyntaxKind) -> bool {
        matches!(
            kind,
            SyntaxKind::BindingIdentifier
                | SyntaxKind::ObjectBindingPattern
                | SyntaxKind::ArrayBindingPattern
        )
    }

    /// `main`'s leaf-target search, verbatim: the first binding node below an
    /// element in document order, found iteratively so a deep computed key
    /// cannot overflow the stack.
    fn main_descendant_binding(
        node: &GreenNode,
        start: TextPosition,
    ) -> Option<(GreenNode, TextPosition, TextRange)> {
        let mut stack: Vec<(GreenNode, TextPosition, TextRange)> = Vec::new();
        main_push_descendant_children(node, start, &mut stack);
        while let Some((child, child_start, range)) = stack.pop() {
            if main_is_binding_kind(child.kind()) {
                return Some((child, child_start, range));
            }
            main_push_descendant_children(&child, child_start, &mut stack);
        }
        None
    }

    fn main_push_descendant_children(
        node: &GreenNode,
        start: TextPosition,
        stack: &mut Vec<(GreenNode, TextPosition, TextRange)>,
    ) {
        let mut children: Vec<(GreenNode, TextPosition, TextRange)> =
            children_with_ranges(node, start)
                .into_iter()
                .filter_map(|(child, range)| match child {
                    GreenElement::Node(child) => Some((child, range.start(), range)),
                    GreenElement::Token(_) => None,
                })
                .collect();
        children.reverse();
        stack.extend(children);
    }

    /// `main`'s property-name read, verbatim: the element's first direct
    /// significant token, unless the property is computed.
    fn main_pattern_property_name(element: &GreenNode, start: TextPosition) -> Option<Box<str>> {
        if element.contains_node(SyntaxKind::ComputedBindingProperty) {
            return None;
        }
        let token = first_token_of(element, start)?;
        match token.kind {
            TokenKind::Ident => Some(token.text.into()),
            TokenKind::String => Some(unquote_string(token.text)),
            TokenKind::Number | TokenKind::BigInt => Some(token.text.into()),
            _ => None,
        }
    }

    /// `main`'s `lower_pattern`, verbatim: the direct-child walks,
    /// the descendant leaf search and the direct-token property name.
    fn main_lower_pattern(
        module: &mut BodyLower,
        node: &GreenNode,
        range: TextRange,
        ty: Option<TypeRefId>,
        mutable: bool,
    ) -> PatId {
        let pat = match node.kind() {
            SyntaxKind::BindingIdentifier => Pat::Bind {
                name: Some(first_identifier(node, range.start())),
                ty,
                mutable,
            },
            SyntaxKind::ObjectBindingPattern => {
                let mut fields = Vec::new();
                let mut rest = None;
                for (element, element_range) in children_with_ranges(node, range.start()) {
                    let GreenElement::Node(element) = element else {
                        continue;
                    };
                    if element.kind() != SyntaxKind::BindingElement {
                        continue;
                    }
                    if element.contains_node(SyntaxKind::BindingRestElement) {
                        rest = main_descendant_binding(&element, element_range.start()).map(
                            |(sub, _, sub_range)| {
                                main_lower_pattern(module, &sub, sub_range, None, mutable)
                            },
                        );
                    } else {
                        let name = main_pattern_property_name(&element, element_range.start());
                        let sub = main_descendant_binding(&element, element_range.start())
                            .map(|(sub, _, sub_range)| {
                                main_lower_pattern(module, &sub, sub_range, None, mutable)
                            })
                            .unwrap_or_else(|| module.pat(element_range, Pat::Wild));
                        fields.push((name, sub));
                    }
                }
                Pat::Object { fields, rest }
            }
            SyntaxKind::ArrayBindingPattern => {
                let mut elements = Vec::new();
                let mut rest = None;
                for (element, element_range) in children_with_ranges(node, range.start()) {
                    let GreenElement::Node(element) = element else {
                        continue;
                    };
                    match element.kind() {
                        SyntaxKind::ArrayBindingHole => elements.push(None),
                        SyntaxKind::BindingElement => {
                            if element.contains_node(SyntaxKind::BindingRestElement) {
                                rest = main_descendant_binding(&element, element_range.start())
                                    .map(|(sub, _, sub_range)| {
                                        main_lower_pattern(module, &sub, sub_range, None, mutable)
                                    });
                            } else {
                                elements.push(
                                    main_descendant_binding(&element, element_range.start()).map(
                                        |(sub, _, sub_range)| {
                                            main_lower_pattern(
                                                module, &sub, sub_range, None, mutable,
                                            )
                                        },
                                    ),
                                );
                            }
                        }
                        _ => {}
                    }
                }
                Pat::Array { elements, rest }
            }
            _ => Pat::Wild,
        };
        module.pat(range, pat)
    }

    // ----------------------------------------------------------- harness

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Walk {
        Main,
        View,
    }

    /// Every binding pattern node of `source` in document order, with the
    /// position its range starts at. Nested patterns are listed too: the two
    /// walks must agree on the duplicate roots as well as the recursion.
    fn collect_binding_patterns(
        node: &GreenNode,
        start: TextPosition,
        out: &mut Vec<(GreenNode, TextPosition)>,
    ) {
        let mut offset = start;
        for child in node.children() {
            let len = child.text_len();
            if let GreenElement::Node(child_node) = &child {
                if main_is_binding_kind(child_node.kind()) {
                    out.push((child_node.clone(), offset));
                }
                collect_binding_patterns(child_node, offset, out);
            }
            offset += len;
        }
    }

    /// Lower every pattern root of `source` into one fresh arena, so the ids,
    /// the pattern table and its source map are compared as one sequence.
    fn lower_patterns(source: &str, walk: Walk) -> (BodyLower, Vec<PatId>, usize) {
        let parsed = parse_with_config(source, ParseConfig::arkts());
        let mut module = BodyLower::default();
        let mut roots = Vec::new();
        collect_binding_patterns(&parsed.green, TextPosition::default(), &mut roots);
        let mut ids = Vec::new();
        for (node, start) in &roots {
            let range = TextRange::at(*start, node.text_len());
            let id = match walk {
                Walk::Main => main_lower_pattern(&mut module, node, range, None, true),
                Walk::View => module.lower_pattern(NodeRef::new(node, *start), None, true),
            };
            ids.push(id);
        }
        (module, ids, roots.len())
    }

    /// Id-level equality with current `main`: the returned ids, the pattern
    /// table, the (empty) expression/type-ref arenas the walk could touch, and
    /// every source-map range.
    fn assert_patterns_agree(source: &str) {
        let (main_module, main_ids, main_roots) = lower_patterns(source, Walk::Main);
        let (view_module, view_ids, view_roots) = lower_patterns(source, Walk::View);
        assert_eq!(main_roots, view_roots, "{source}: pattern roots");
        assert_eq!(main_ids, view_ids, "{source}: pattern ids");
        assert_eq!(
            main_module.body.patterns, view_module.body.patterns,
            "{source}: pattern table"
        );
        assert_eq!(
            main_module.body.exprs, view_module.body.exprs,
            "{source}: expression table"
        );
        assert_eq!(
            main_module.body.type_refs, view_module.body.type_refs,
            "{source}: type-ref table"
        );
        assert_eq!(
            main_module.pat_ranges, view_module.pat_ranges,
            "{source}: pattern source map"
        );
        assert_eq!(
            main_module.type_ref_ranges, view_module.type_ref_ranges,
            "{source}: type-ref source map"
        );
        assert_eq!(
            main_module.expr_ranges, view_module.expr_ranges,
            "{source}: expression source map"
        );
    }

    // ------------------------------------------------------ equivalence

    /// Shapes on which the view must answer exactly current `main`: object and
    /// array patterns, rest, defaults, computed keys, nesting, shorthand, holes,
    /// parameter/catch/for-head patterns, recovery/junk, decorators and
    /// Unicode/CRLF.
    #[test]
    fn the_pattern_lowering_matches_current_main() {
        for source in PATTERN_SHAPES {
            assert_patterns_agree(source);
        }
    }

    /// A root annotation type reaches a root identifier bind and nothing
    /// below it: an object/array pattern declares its own leaves and `main`
    /// never hands the annotation down to them.
    #[test]
    fn the_root_type_slot_is_not_inherited_by_nested_patterns() {
        for (source, typed_binds) in [
            ("function f(a: T) {}", 1),
            ("function f({ a: b, c: [d] }: T) {}", 0),
        ] {
            let parsed = parse_with_config(source, ParseConfig::arkts());
            let mut roots = Vec::new();
            collect_binding_patterns(&parsed.green, TextPosition::default(), &mut roots);
            let (node, start) = roots.first().expect("a parameter pattern");
            let range = TextRange::at(*start, node.text_len());
            let mut main_module = BodyLower::default();
            let main_ty = main_module.type_ref(range, TypeRef::Unknown);
            let main_id = main_lower_pattern(&mut main_module, node, range, Some(main_ty), true);
            let mut view_module = BodyLower::default();
            let view_ty = view_module.type_ref(range, TypeRef::Unknown);
            let view_id =
                view_module.lower_pattern(NodeRef::new(node, *start), Some(view_ty), true);
            assert_eq!(main_ty, view_ty, "{source}: the annotation's type-ref id");
            assert_eq!(main_id, view_id, "{source}: root id");
            assert_eq!(
                main_module.body, view_module.body,
                "{source}: pattern and type-ref tables"
            );
            assert_eq!(
                main_module.pat_ranges, view_module.pat_ranges,
                "{source}: pattern source map"
            );
            let observed = view_module
                .body
                .patterns
                .iter()
                .filter(|pattern| matches!(pattern, Pat::Bind { ty: Some(_), .. }))
                .count();
            assert_eq!(
                observed, typed_binds,
                "{source}: only a root identifier bind carries the annotation"
            );
        }
    }

    /// A pattern-root walk that only records non-empty sources would hide a
    /// parser/view drift, so the matrix's measured root count is pinned too.
    #[test]
    fn the_pattern_matrix_root_count_is_pinned() {
        let mut roots = 0;
        for source in PATTERN_SHAPES {
            let (_, _, count) = lower_patterns(source, Walk::View);
            roots += count;
        }
        assert_eq!(
            roots, 154,
            "measured pattern-root count of the shape matrix"
        );
    }

    /// The committed corpus is the second frozen input: every binding pattern
    /// in every source is lowered by both walks and compared id for id.
    #[test]
    fn the_pattern_corpus_agrees_id_for_id() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/reference/syntax");
        let mut positives = 0;
        let mut positive_patterns = 0;
        for case in arkts_lsp_test_support::legacy_corpus::load(
            &root,
            arkts_lsp_test_support::legacy_corpus::POSITIVE_MANIFEST,
        )
        .expect("migrated positive corpus")
        {
            positives += 1;
            assert_patterns_agree(&case.source);
            positive_patterns += lower_patterns(&case.source, Walk::View).2;
        }
        assert_eq!(positives, 149);
        assert_eq!(
            positive_patterns, 138,
            "measured pattern-root count of the positive corpus"
        );

        let recovery = arkts_lsp_test_support::legacy_corpus::load(
            &root,
            arkts_lsp_test_support::legacy_corpus::RECOVERY_MANIFEST,
        )
        .expect("migrated recovery corpus");
        let mut recovery_patterns = 0;
        for case in &recovery {
            assert_patterns_agree(&case.source);
            recovery_patterns += lower_patterns(&case.source, Walk::View).2;
        }
        assert_eq!(
            recovery_patterns, 80,
            "measured pattern-root count of the recovery corpus"
        );
    }

    // --------------------------------------------------------- integration

    /// The production path (`BodyMap::lower`) is the consumer under migration:
    /// its own arena must carry the view's leaves, mutability and ranges.
    ///
    /// The arena is read in lowering order (a pattern's children precede it),
    /// so a `Bind` scan is the document-ordered leaf list; walking each root
    /// again would report every nested leaf twice.
    #[test]
    fn the_production_body_map_lowers_the_pattern_leaves() {
        for (source, expected) in [
            ("function f() { const { a: b, c } = v; }", &["b", "c"][..]),
            (
                "function f() { const [a, , ...rest] = v; }",
                &["a", "rest"][..],
            ),
            ("function f({ a = 1, b: [c] }) {}", &["a", "c"][..]),
            ("try {} catch ({ message }) {}", &["message"][..]),
            ("class A { m({ a, b }: T) { return a; } }", &["a", "b"][..]),
            (
                "function f() { const { [k]: a, ...rest } = v; }",
                &["a", "rest"][..],
            ),
            ("for (const { item } of xs) {}", &["item"][..]),
        ] {
            let parsed = parse_with_config(source, ParseConfig::arkts());
            let map = BodyMap::lower(&parsed);
            let mut leaves = Vec::new();
            for def in map.defs().iter().chain(map.module_def()) {
                for (id, pattern) in def.body.patterns.iter().enumerate() {
                    assert!(
                        def.source_map.pat_range(PatId::from_index(id)).is_some(),
                        "{source}: every lowered pattern has a source range"
                    );
                    if let Pat::Bind {
                        name: Some(name), ..
                    } = pattern
                    {
                        leaves.push(name.to_string());
                    }
                }
            }
            assert_eq!(leaves, expected, "{source}: production pattern leaves");
        }
    }

    /// `const` binds immutably and `let`/`var`/parameters bind mutably; the
    /// view must carry the caller's flag into every `Pat::Bind` it lowers.
    #[test]
    fn lowered_binds_keep_the_mutability_flag() {
        for (source, mutable) in [
            ("function f() { const { a } = v; }", false),
            ("function f() { let { a } = v; }", true),
            ("function f() { var { a } = v; }", true),
            ("function f({ a }) {}", true),
            ("try {} catch ({ a }) {}", true),
        ] {
            let parsed = parse_with_config(source, ParseConfig::arkts());
            let map = BodyMap::lower(&parsed);
            let mut flags = Vec::new();
            for def in map.defs().iter().chain(map.module_def()) {
                for pattern in &def.body.patterns {
                    if let Pat::Bind { mutable, .. } = pattern {
                        flags.push(*mutable);
                    }
                }
            }
            assert!(
                !flags.is_empty() && flags.iter().all(|flag| *flag == mutable),
                "{source}: bind mutability {flags:?}"
            );
        }
    }

    const PATTERN_SHAPES: &[&str] = &[
        "const { a } = v;",
        "const { a: b } = v;",
        "const { a = 1 } = v;",
        "const { a: b = 1 } = v;",
        "const { \"s\": a } = v;",
        "const { 1: a } = v;",
        "const { [k]: a } = v;",
        "const { [a.b.c]: d } = v;",
        "const { ...rest } = v;",
        "const { a, ...rest } = v;",
        "const { a: { b: { c } } } = v;",
        "const { a, b: { c } } = v;",
        "const { a: [b, c] } = v;",
        "const { [key]: { nested } } = v;",
        "const [a] = v;",
        "const [a, , b] = v;",
        "const [ , ] = v;",
        "const [a = 1, b] = v;",
        "const [...rest] = v;",
        "const [a, ...rest] = v;",
        "const [{ x }] = v;",
        "const [[a], [b]] = v;",
        "const {} = v;",
        "const [] = v;",
        "const { a, } = v;",
        "const [a, b,] = v;",
        "const { a: b = f(1) } = v;",
        "const { a: b = (x) => x } = v;",
        "const { [Symbol.iterator]: it } = v;",
        "const { [`t${i}`]: v } = o;",
        "function f(a) {}",
        "function f({ a, b: c = 1 }) {}",
        "function f([a, , b]) {}",
        "function f({ a }: T) {}",
        "function f([a]: number[]) {}",
        "function f(a, { b }, [c]) {}",
        "function f(...[a, b]) {}",
        "function f({ a = 1, b: { c } = {} }) {}",
        "function f({}: T) {}",
        "function f({ a }: { a: number }) {}",
        "const f = ({ a }) => a;",
        "const f = ([a]) => a;",
        "const f = (a, { b }) => b;",
        "try {} catch ({ message }) {}",
        "try {} catch ([a, b]) {}",
        "for (const { a } of xs) {}",
        "for (const [a, , b] of xs) {}",
        "class A { constructor({ a, b }: T) {} }",
        "class A { m([a, b]) {} }",
        "let [a] = v;",
        "var { a } = v;",
        "const { 名字: 值 } = v;",
        "const {\r\n  a: b,\r\n  c = 1\r\n} = v;",
        "const [a = { b }] = v;",
        "const { a: b = c ? { d: e } : [f] } = v;",
        "const { a = , b } = v;",
        "const { : x } = v;",
        "const { a: b }",
        "const [a",
        "const { ...rest, a } = v;",
        "function f(@Dec({ x: 1 }) { a }) {}",
        "function f(@Dec x) {}",
    ];
}
