//! The nominal type environment: the one seam through which inference asks
//! what a **named** type looks like — its members, its bases and its declared
//! type parameters — without knowing whether the name was declared by the
//! project or by the SDK.
//!
//! [`TyData::Reference`](super::TyData::Reference) is deliberately structural:
//! it records the written path and the generic arguments and nothing else, so
//! the interned type core stays free of declarations, files and URIs
//! ([`super`]). Everything that needs a *declaration* therefore goes through a
//! [`NominalEnv`] implementation handed to inference:
//!
//! * the project half resolves the name through the module graph/DefMap the
//!   navigation layer already owns (imports, re-exports, local bodies);
//! * the SDK half resolves it through
//!   [`SdkSurface`](crate::analysis::sdk_surface::SdkSurface), the single
//!   owner of the SDK public type surface.
//!
//! One declared detail is *display* data rather than type structure:
//! [`NominalSignature::declared`] carries the declaration's own rendered text
//!  so signature help can present a nominal candidate the way the
//! SDK surface and a same-scope `function` group present theirs. It is an
//! opaque string the type core never reads, never compares and never resolves —
//! the members, bases and parameter types beside it stay the only things
//! inference consumes — so the "no declarations, files or URIs" rule above is
//! about *structure*, and this one field is a verbatim copy of text the surface
//! already rendered. Nothing else in `ty/**` reads it, and production code never
//! compares two `NominalSignature`s, so its presence in [`PartialEq`] is inert
//! today; a future `==` over signatures would compare display text too.
//!
//! A second declared detail travels the same way: [`NominalMember::origin`]
//! says whether the member's declaration lives in a project file or in a file
//! the SDK owns. It is the shared model's own answer to "project or SDK?",
//! carried beside the member so a consumer no longer has to ask "is *this*
//! document the one that declares the name?" to tell the two apart (issue
//! Like the declared text it is not type structure, and nothing in
//! `ty/**` reads it.
//!
//! Both produce the same [`NominalType`], and inference consumes that one
//! shape, which is what keeps a project declaration and an SDK declaration on
//! one inference path. An implementation is a **pure read**: it may look at
//! open documents and already-published frozen inputs and must never read
//! through the provider or the filesystem (roadmap `R1-NO-QUERY-IO`).
//!
//! Degradation is data, not silence: a bound hit, a cycle or an unresolvable
//! name is reported in [`NominalType::degraded`], and
//! [`NominalType::complete`] is exactly `degraded.is_empty()`. A caller that
//! must not guess (the navigation surfaces, the checker's member access)
//! refuses on an incomplete answer; a caller that merely wants a display type
//! may still use the members it did receive.

use crate::analysis::ty::{FnParam, TyId, TypeReference};
use crate::text::TextRange;
use std::path::PathBuf;

/// Why a nominal type could not be fully resolved.
///
/// The variants are the ty-core spelling of the surface's own degradation
/// reasons ([`crate::analysis::sdk_surface::Degradation`]); the adapter maps
/// one onto the other so `analysis::ty` stays independent of the surface.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Degradation {
    /// A base type named by `extends`/`implements` did not resolve to a
    /// declaration, so inherited members are unknown.
    UnresolvedBase,
    /// The heritage chain revisits a type already on the walk: the members
    /// above the cycle are not enumerated again.
    HeritageCycle,
    /// The heritage walk reached its depth bound
    /// ([`crate::analysis::sdk_surface::MAX_HERITAGE_DEPTH`] for the SDK
    /// half), so deeper bases were not visited.
    TraversalBound,
    /// The member list reached the environment's bound, so trailing members
    /// were not enumerated.
    MemberBound,
    /// A member's type mentions a type parameter that this instantiation does
    /// not bind, so that member's type is not substituted.
    TypeParameter,
    /// A member's type named something the environment could not resolve.
    UnresolvedType,
}

impl Degradation {
    /// The stable word a trace or a diagnostic uses for this reason. Kept
    /// short and machine-matchable; the doc comment is the prose.
    pub fn reason(self) -> &'static str {
        match self {
            Degradation::UnresolvedBase => "unresolved-base",
            Degradation::HeritageCycle => "heritage-cycle",
            Degradation::TraversalBound => "traversal-bound",
            Degradation::MemberBound => "member-bound",
            Degradation::TypeParameter => "type-parameter",
            Degradation::UnresolvedType => "unresolved-type",
        }
    }
}

/// The declaration's **rendered surface text** for one nominal call signature
/// the signature header (`m(value: number)`,
/// `pair<T, U>(x: T, y: U)`) and each declared parameter's text
/// (`value: number`, `...xs: string[]`), parallel to
/// [`NominalSignature::params`].
///
/// "Rendered" is load-bearing in both directions. The text is the surface
/// reader's rendering, so it is not necessarily the literal source bytes; and
/// it is only present when the environment could substitute the reference's
/// type arguments into it — [`NominalSignature::declared`] is `None` otherwise.
/// A member inherited from `Base<T>` and read on `Sub extends Base<number>`
/// therefore carries `g(x: number)` where the source spells `g(x: T)`, and so
/// does a member of a directly referenced `Box<number>`; a
/// declaration text the substitution could not reach — a parameter the
/// reference leaves unbound, or a type expression the reader keeps verbatim
/// (`keyof T`, a conditional type, an indexed access) — carries no declared text
/// and is presented from its instantiated display.
///
/// Presentation data only — the shared selection never reads it. The text (not
/// a source span) is what travels because a nominal declaration may live in
/// another module, so a span into the query document would be wrong.
#[derive(Clone, PartialEq, Debug)]
pub struct DeclaredSignature {
    /// The declaration's header, its name through the parameter list's closing
    /// `)`: `run(value: number)`, `pair<T, U>(x: T, y: U)`, `(content?: string)`
    /// for a nameless call signature, `constructor(value: number)`.
    pub label: Box<str>,
    /// Each declared parameter's rendered text, in source order, parallel to
    /// [`NominalSignature::params`] and therefore to the instantiated
    /// signature's parameter list: a surface signature renders both lists from
    /// the same declaration parameters, so the lengths agree.
    pub params: Vec<Box<str>>,
}

/// One interned call signature of a nominal member: the parameters, the
/// return type, and the callable's own declared type-parameter names.
///
/// This is the ty-core spelling of one **overload signature** a declaration
/// offers. The whole group travels with
/// [`NominalMember::overloads`], so inference runs the one shared selection
/// (`super::overload`) over a class method or constructor exactly as it does
/// over a same-scope `function` group, with no second engine.
#[derive(Clone, PartialEq, Debug)]
pub struct NominalSignature {
    /// The declared parameters, in source order, with their instantiated types.
    pub params: Vec<FnParam>,
    /// The declared return type.
    pub ret: TyId,
    /// The callable's own declared type-parameter names (`<T, U>`), in source
    /// order, each with its interned `extends` constraint (P4.5a). A call
    /// site's arguments bind them per candidate before assignability runs.
    pub type_params: Vec<(Box<str>, Option<TyId>)>,
    /// The declaration's rendered surface text for this signature (issue
    /// parallel to [`params`](Self::params), **when that text is a
    /// faithful declaration surface for the instantiation**: `Some` for a
    /// declaration whose type parameters this reference binds — an inherited
    /// `Base<number>` member reads `g(x: number)`, and so does a directly
    /// referenced `Box<number>`'s `m(x: T)` since — and `None` when
    /// the rendered header still spells one of the referenced declaration's
    /// type parameters, either because no argument bound it or because its
    /// expression is one the surface reader keeps verbatim. A `None`
    /// candidate is presented from its instantiated display instead — the
    /// pre- rendering, never an unsubstituted declaration text. Carried as
    /// text, not a span, because the declaration may live in another module;
    /// the presentation layer renders the candidate from it exactly as a
    /// same-scope `function` group renders from its lowered spans.
    pub declared: Option<DeclaredSignature>,
}

impl NominalSignature {
    /// The signature as a [`FunctionSig`](super::FunctionSig) for the shared
    /// selection's instantiation step.
    pub fn function_sig(&self) -> super::FunctionSig {
        super::FunctionSig {
            params: self.params.clone(),
            ret: self.ret,
        }
    }
}

/// Where a member's declaration lives, as the shared model records it: a
/// project source file, or a file the SDK owns.
///
/// [`NominalMember::origin`] carries it so a consumer can tell a project
/// declaration from an SDK one **without** asking whether the querying document
/// is the one that declares the name. The fact itself belongs to
/// the SDK model ([`owns_declaration_file`]); the SDK half of [`NominalEnv`]
/// reads it off the declaration's own module while it builds the shape, so the
/// two declaration sources stay distinguishable at the one place that already
/// knows both.
///
/// **Ownership, not ambientness.** The SDK declares more than its ambient/global
/// areas: `api/@ohos.*` and `api/@hms.*` module classes and the `kits/**`
/// barrels are the SDK's too, reached through an import. The ownership
/// predicate covers every area; an earlier version of this field asked the
/// ambient predicate instead and read those SDK modules as project declarations
///
/// [`owns_declaration_file`]: crate::resolution::sdk::SdkModel::owns_declaration_file
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DeclOrigin {
    /// The declaration is a project source file's own.
    Project,
    /// The declaration is a file the SDK owns — an ambient/global area
    /// (`<root>`, `component/**`, `api/global/**`) or an SDK module area
    /// (`api/**`, `kits/**`).
    Sdk,
}

impl DeclOrigin {
    /// Whether the declaration is a project source file's own.
    pub fn is_project(self) -> bool {
        matches!(self, Self::Project)
    }
}

/// One member of a nominal type.
#[derive(Clone, PartialEq, Debug)]
pub struct NominalMember {
    /// The member name exactly as the declaration spells it (an identifier or
    /// a string-literal name's value).
    pub name: Box<str>,
    /// The member's type. A method or property whose declaration is callable
    /// is a [`TyData::Function`](super::TyData::Function).
    pub ty: TyId,
    /// The member is optional: `name?: T` or a parameter with a default.
    pub optional: bool,
    /// The member is callable (a method, a call signature, a function-typed
    /// property). Inference reads it for `call_ty` and for `new`.
    pub callable: bool,
    /// The member comes from a base type rather than the declaration itself.
    pub inherited: bool,
    /// Where this member's declaration lives: a project file or one the SDK
    /// owns. The declaration site is the first one that declared
    /// the name, exactly like the member list itself (a later site of the same
    /// name is skipped below), so the origin and the member always describe the
    /// same declaration.
    pub origin: DeclOrigin,
    /// The member's declared **overload signatures**, in source order, with
    /// implementation declarations excluded. Empty for a
    /// non-callable member and for a member whose declarations the environment
    /// could not read. A single signature is a group of one; inference only
    /// reroutes a call through selection when the group has more than one
    /// candidate, so every non-overloaded member keeps its historical path.
    pub overloads: Vec<NominalSignature>,
}

/// The resolved shape of a named type.
#[derive(Clone, PartialEq, Debug)]
pub struct NominalType {
    /// The declaration's own members (not the bases'), in declaration order.
    pub members: Vec<NominalMember>,
    /// The base types named by `extends`/`implements`, in source order, as
    /// written: the walk is the caller's, so a base that is itself generic
    /// keeps its arguments.
    pub bases: Vec<TypeReference>,
    /// The declared type-parameter names, in declaration order. A caller that
    /// instantiates `Reference(path, args)` substitutes these positionally.
    pub type_parameters: Vec<Box<str>>,
    /// Whether the member list and the base list are known in full.
    pub complete: bool,
    /// Every reason the answer is not complete; empty exactly when
    /// [`complete`](Self::complete) is true.
    pub degraded: Vec<Degradation>,
}

impl NominalType {
    /// The member named `name`, if the declaration itself has one.
    pub fn member(&self, name: &str) -> Option<&NominalMember> {
        self.members
            .iter()
            .find(|member| member.name.as_ref() == name)
    }

    /// Whether the answer is complete. Kept as a method so the invariant lives
    /// in one place: it is exactly an empty [`degraded`](Self::degraded) list.
    pub fn is_complete(&self) -> bool {
        self.degraded.is_empty()
    }
}

/// One declaration a nominal type names, in the crate's own coordinates.
///
/// The path/range pair is the same declaration identity navigation answers
/// with, so a type query and a definition query never disagree about the site
/// The name is carried for the tests and traces that report what
/// was found; the range is the authoritative coordinate.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct NominalDeclaration {
    /// The declaring module's path.
    pub path: PathBuf,
    /// The declaration's own name token.
    pub name_range: TextRange,
    /// The declared name, when the declaration spells one.
    pub name: Option<Box<str>>,
}

/// The environment inference consults for a named type it cannot resolve
/// structurally.
///
/// `None` means *the name is not a type this environment knows* — a primitive,
/// a type parameter or a name no declaration introduces. It never means "the
/// read failed": a declaration that exists but could not be enumerated in full
/// answers `Some` with [`NominalType::complete`] false.
pub trait NominalEnv {
    /// Resolve `reference` (the written path plus its generic arguments) to a
    /// declaration's shape. Implementations are read-only and must not read
    /// through the provider; `types` is the interner the member types are
    /// built in, so every implementation interns through the one core.
    fn nominal(
        &self,
        types: &crate::analysis::ty::TyInterner,
        reference: &TypeReference,
    ) -> Option<NominalType>;

    /// The declarations `reference` names in the environment's module, in
    /// resolution order.
    ///
    /// This is the **identity** half of [`nominal`](Self::nominal): the shape
    /// answers a type's members, while a navigation query needs the declaration
    /// sites. `None` means the environment cannot name any declaration for the
    /// reference — a primitive, an unreadable module, or a name no declaration
    /// introduces. A name that resolves to a declaration with a degraded shape
    /// is still a declaration; completeness is the caller's separate question
    fn declarations(&self, _reference: &TypeReference) -> Option<Vec<NominalDeclaration>> {
        None
    }
}

/// A degenerate environment: no name resolves. The default for every entry
/// point that was written before a nominal environment existed, so a caller
/// that has none keeps the historical "named receiver ⇒ `unknown`" reading
/// instead of a fabricated one.
pub struct NoNominal;

impl NominalEnv for NoNominal {
    fn nominal(
        &self,
        _types: &crate::analysis::ty::TyInterner,
        _reference: &TypeReference,
    ) -> Option<NominalType> {
        None
    }
}
